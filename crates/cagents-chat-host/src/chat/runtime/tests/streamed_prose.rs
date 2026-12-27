//! What prose costs that a provider streams word by word.

use super::{LocalHandle, preflight};
use crate::{
    agent::Provider,
    chat::{Launch, protocol::claude},
    model::LaunchRecipe,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write as _,
    time::{Duration, Instant},
};

/// What a word costs the helper of a chat no window shows, from the
/// provider's pipe to the resident state, early in a conversation and late in
/// one. `cat` gives Claude's frames in the provider's place.
#[test]
#[ignore = "a measurement; run explicitly on an optimized build with --ignored --nocapture"]
fn measure_a_streamed_word() {
    const WORDS: usize = 4_000;
    for (chat, replies, agents) in [("short", 1, 1), ("long", 128, 250)] {
        for child in [false, true] {
            let mut times: Vec<_> = (0..5)
                .map(|_| stream_words(WORDS, replies, agents, child))
                .collect();
            times.sort_unstable();
            let (time, state) = times[2];
            println!(
                "{chat} chat, {}: {:.1} µs a word (from {:.1} to {:.1}), {state} bytes of state",
                if child { "a subagent's" } else { "its own" },
                time.as_secs_f64() * 1e6 / WORDS as f64,
                times[0].0.as_secs_f64() * 1e6 / WORDS as f64,
                times[4].0.as_secs_f64() * 1e6 / WORDS as f64,
            );
        }
    }
}

/// How long `words` took to pass, and the size of the state besides the
/// transcript.
fn stream_words(words: usize, replies: usize, agents: usize, child: bool) -> (Duration, usize) {
    let directory = tempfile::tempdir().unwrap();
    let (mut spec, mut adapter) = claude::create(&Launch {
        provider: Provider::Claude,
        recipe: LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                directory.path().to_string_lossy().into_owned(),
            )]
            .into(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    })
    .unwrap();
    let session = spec
        .arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--session-id="))
        .expect("a fresh Claude launch names its session")
        .to_owned();
    let mut initial = adapter.initialize().unwrap();

    let mut number = 0;
    let mut line = |mut frame: Value| {
        number += 1;
        frame["session_id"] = json!(session);
        frame["uuid"] = json!(format!("frame-{number}"));
        format!("{frame}\n")
    };
    let agent = |id: &str| {
        json!({"type":"assistant","parent_tool_use_id":null,"message":{"id":format!("call-{id}"),
            "content":[{"type":"tool_use","id":id,"name":"Agent",
                "input":{"description":"Check how the change behaves","prompt":"Check it."}}]}})
    };
    let commands: Vec<_> = (0..90)
        .map(|index| {
            json!({"name":format!("skill-{index}"),"argumentHint":"",
                "description":"Use this when the task needs it, and not otherwise. ".repeat(6)})
        })
        .collect();
    let mut before = line(json!({"type":"control_response","response":{
        "subtype":"success","request_id":initial.writes[0]["request_id"],
        "response":{"commands":commands}}}));
    for reply in 0..replies {
        before += &line(
            json!({"type":"assistant","parent_tool_use_id":null,"message":{
            "id":format!("reply-{reply}"),
            "content":[{"type":"text","text":"An earlier reply. ".repeat(40)}]}}),
        );
    }
    for index in 0..agents {
        before += &line(agent(&format!("agent-{index}")));
    }
    // Only the newest agents keep what they said in the state.
    let newest = format!("agent-{}", agents - 1);
    let parent = child.then_some(newest.as_str());
    let mut streamed = String::new();
    for event in [
        json!({"type":"message_start","message":{"id":"streamed"}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
    ]
    .into_iter()
    .chain((0..words).map(|_| {
        json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":"word "}})
    })) {
        streamed += &line(json!({"type":"stream_event","parent_tool_use_id":parent,"event":event}));
    }
    // Shows in the state without a read of the transcript.
    streamed += &line(agent("last"));

    let earlier = directory.path().join("earlier");
    fs::write(&earlier, before).unwrap();
    let pipe = directory.path().join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    // Open for reading too, so that opening it waits for no reader.
    let mut provider = fs::File::options()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();
    spec.program = "/bin/cat".into();
    spec.arguments = [&earlier, &pipe]
        .map(|path| path.to_string_lossy().into_owned())
        .into();
    let store = preflight(&spec, &mut initial).unwrap();
    let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let reaches = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = handle.0.state.lock().unwrap();
            if state.subagents.len() == count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the frames never passed: {:?}",
                state.error
            );
            drop(state);
            std::thread::sleep(Duration::from_micros(200));
        }
    };
    reaches(agents);
    let started = Instant::now();
    provider.write_all(streamed.as_bytes()).unwrap();
    reaches(agents + 1);
    let elapsed = started.elapsed();

    let mut state = handle.0.state.lock().unwrap().clone();
    let said: usize = if child {
        state
            .subagents
            .iter()
            .map(|agent| text_bytes(&agent.items))
            .sum()
    } else {
        text_bytes(&handle.snapshot(None).unwrap().items)
    };
    assert!(said >= words * "word ".len(), "only {said} bytes arrived");
    for agent in &mut state.subagents {
        agent.items.clear();
    }
    let size = serde_json::to_vec(&state).unwrap().len();
    drop(provider);
    let _ = handle.close();
    (elapsed, size)
}

fn text_bytes(items: &[std::sync::Arc<crate::chat::Item>]) -> usize {
    items
        .iter()
        .map(|item| match &item.content {
            crate::chat::ItemContent::Text { text, .. } => text.len(),
            _ => 0,
        })
        .sum()
}
