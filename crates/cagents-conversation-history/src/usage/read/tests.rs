use super::*;
use serde_json::{Value, json};
use std::io::Write as _;

const CHAT: &str = "11111111-1111-4111-8111-111111111111";
const HELPER: &str = "22222222-2222-4222-8222-222222222222";

fn write(path: &Path, records: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

fn read(provider: Provider, path: &Path, place: &Place, until_ms: Option<i64>) -> Step {
    step(
        provider,
        path,
        place,
        u64::MAX,
        until_ms,
        &AtomicBool::new(false),
    )
    .unwrap()
}

fn all(provider: Provider, path: &Path) -> Vec<Used> {
    read(provider, path, &Place::default(), None).used
}

fn claude(response: &str, second: u32, output: u64) -> Value {
    json!({
        "type": "assistant",
        "timestamp": format!("2026-12-01T10:00:{second:02}.000Z"),
        "sessionId": CHAT,
        "cwd": "/shop",
        "message": {
            "id": response,
            "model": "claude-opus-5-6",
            "usage": {
                "input_tokens": 10,
                "cache_read_input_tokens": 2_000,
                "cache_creation_input_tokens": 300,
                "cache_creation": {"ephemeral_1h_input_tokens": 100},
                "output_tokens": output,
            },
        },
    })
}

#[test]
fn each_part_of_a_claude_response_repeats_its_figures() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chat.jsonl");
    write(
        &path,
        &[
            json!({"type": "user", "message": {"content": "say \"output_tokens\""}}),
            claude("one", 1, 5),
            claude("one", 1, 5),
            claude("one", 2, 40),
            claude("two", 3, 7),
        ],
    );
    let used = all(Provider::Claude, &path);
    assert_eq!(
        used.iter()
            .map(|used| used.tokens.output)
            .collect::<Vec<_>>(),
        [5, 40, 7]
    );
    assert_eq!(used[0].id, used[1].id);
    assert_ne!(used[1].id, used[2].id);
    assert_eq!(
        used[0],
        Used {
            id: used[0].id,
            at_ms: 1_796_119_201_000,
            conversation: CHAT.into(),
            directory: "/shop".into(),
            model: "claude-opus-5-6".into(),
            speed: Speed::Standard,
            context: Context::Short,
            helper: false,
            tokens: Response {
                input: 10,
                cached: 2_000,
                written: 200,
                written_long: 100,
                output: 5,
            },
            reported: None,
        }
    );
}

#[test]
fn a_claude_helper_counts_for_the_chat_that_started_it() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join(CHAT).join("subagents/agent-a1.jsonl");
    write(&path, &[claude("one", 1, 5)]);
    let used = all(Provider::Claude, &path);
    assert!(used[0].helper);
    assert_eq!(used[0].conversation, CHAT);
}

fn codex_meta(id: &str, session: &str, source: Value) -> Value {
    json!({
        "timestamp": "2026-12-01T10:00:00.000Z",
        "type": "session_meta",
        "payload": {
            "id": id,
            "session_id": session,
            "originator": "cagents",
            "source": source,
            "cwd": "/shop",
        },
    })
}

fn codex_turn(model: &str) -> Value {
    json!({
        "timestamp": "2026-12-01T10:00:00.000Z",
        "type": "turn_context",
        "payload": {"model": model, "cwd": "/shop/.worktrees/cart"},
    })
}

/// Input, cached input and output: in all, and of the latest response.
fn codex_count(total: [u64; 3], last: [u64; 3]) -> Value {
    let tokens = |[input, cached, output]: [u64; 3]| {
        json!({
            "input_tokens": input,
            "cached_input_tokens": cached,
            "output_tokens": output,
            "reasoning_output_tokens": 1,
        })
    };
    json!({
        "timestamp": "2026-12-01T10:00:09.000Z",
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": {"total_token_usage": tokens(total), "last_token_usage": tokens(last)},
        },
    })
}

#[test]
fn codex_totals_are_taken_apart_into_responses() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("rollout.jsonl");
    write(
        &path,
        &[
            codex_meta(CHAT, CHAT, json!("vscode")),
            codex_turn("gpt-6.3-astra"),
            codex_count([1_000, 600, 50], [1_000, 600, 50]),
            // A failed request repeats the latest figures.
            codex_count([1_000, 600, 50], [1_000, 600, 50]),
            codex_turn("gpt-6.1-terra"),
            codex_count([3_000, 2_400, 80], [2_000, 1_800, 30]),
        ],
    );
    let read = read(Provider::Codex, &path, &Place::default(), None);
    assert!(read.place.hosted());
    let used: Vec<_> = read
        .used
        .iter()
        .map(|used| {
            let tokens = used.tokens;
            (
                used.model.as_str(),
                tokens.input,
                tokens.cached,
                tokens.output,
            )
        })
        .collect();
    assert_eq!(
        used,
        [
            ("gpt-6.3-astra", 400, 600, 50),
            ("gpt-6.1-terra", 200, 1_800, 30)
        ]
    );
    assert_eq!(read.used[0].conversation, CHAT);
    assert_eq!(read.used[0].directory, Path::new("/shop/.worktrees/cart"));
    assert!(!read.used[0].helper);
}

#[test]
fn a_resumed_codex_thread_does_not_count_its_past_again() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("rollout.jsonl");
    write(
        &path,
        &[
            codex_meta(CHAT, CHAT, json!("cli")),
            codex_count([90_000, 80_000, 4_000], [1_000, 900, 10]),
        ],
    );
    let used = all(Provider::Codex, &path);
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].tokens.input, 100);
    assert_eq!(used[0].tokens.output, 10);
}

#[test]
fn a_codex_helper_counts_for_the_thread_a_person_started() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("rollout.jsonl");
    let spawned = json!({"subagent": {"thread_spawn": {"parent_thread_id": "another-helper"}}});
    write(
        &path,
        &[
            codex_meta(HELPER, CHAT, spawned),
            // The thread it was forked from, copied after its own.
            codex_meta(CHAT, CHAT, json!("cli")),
            codex_count([1_000, 600, 50], [1_000, 600, 50]),
        ],
    );
    let used = all(Provider::Codex, &path);
    assert_eq!(used[0].conversation, CHAT);
    assert!(used[0].helper);
}

#[test]
fn what_a_codex_fork_copied_is_not_counted_again() {
    let at = |mut record: Value, time: &str| {
        record["timestamp"] = format!("2026-12-01T10:00:{time}Z").into();
        record
    };
    let mut fork = codex_meta(HELPER, HELPER, json!("cli"));
    fork["payload"]["forked_from_id"] = CHAT.into();
    let helper = codex_meta(
        HELPER,
        CHAT,
        json!({"subagent": {"thread_spawn": {"parent_thread_id": CHAT}}}),
    );
    for meta in [fork, helper] {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("rollout.jsonl");
        write(
            &path,
            &[
                at(meta, "00.000"),
                // Copied at once, whenever they were first written.
                at(codex_turn("gpt-6.1-terra"), "00.010"),
                at(codex_count([1_000, 600, 50], [1_000, 600, 50]), "00.010"),
                at(
                    codex_count([3_000, 2_400, 80], [2_000, 1_800, 30]),
                    "00.900",
                ),
                // Its own first turn, which goes on from the copied total.
                at(codex_turn("gpt-6.3-astra"), "05.000"),
                at(
                    codex_count([3_000, 2_400, 80], [2_000, 1_800, 30]),
                    "05.100",
                ),
                at(codex_count([3_500, 2_700, 90], [500, 300, 10]), "05.600"),
            ],
        );
        // The copying is remembered between steps.
        let mut place = Place::default();
        let mut used = Vec::new();
        loop {
            let step = step(
                Provider::Codex,
                &path,
                &place,
                1,
                None,
                &AtomicBool::new(false),
            )
            .unwrap();
            used.extend(step.used);
            place = step.place;
            if !step.more {
                break;
            }
        }
        assert_eq!(used.len(), 1, "{used:?}");
        assert_eq!(used[0].model, "gpt-6.3-astra");
        assert_eq!((used[0].tokens.input, used[0].tokens.output), (200, 10));
    }
}

fn omp(id: &str, cost: f64) -> Value {
    json!({
        "type": "message",
        "id": id,
        "timestamp": "2026-12-01T10:00:09.000Z",
        "message": {
            "role": "assistant",
            "model": "house-model",
            "responseId": id,
            "usage": {
                "input": 10, "output": 20, "cacheRead": 30, "cacheWrite": 40,
                "totalTokens": 100, "cost": {"total": cost},
            },
        },
    })
}

#[test]
fn omp_says_what_a_response_cost_where_it_knows() {
    let folder = tempfile::tempdir().unwrap();
    let chat = folder.path().join(format!("20261201_{CHAT}"));
    let session = |id: &str| {
        json!({
            "type": "session", "id": id, "timestamp": "2026-12-01T10:00:00.000Z",
            "cwd": "/shop",
        })
    };
    let own = chat.with_extension("jsonl");
    write(&own, &[session(CHAT), omp("one", 0.25), omp("two", 0.0)]);
    let used = all(Provider::Omp, &own);
    assert_eq!(
        used.iter().map(|used| used.reported).collect::<Vec<_>>(),
        [Some(250_000), None]
    );
    assert_eq!(used[0].conversation, CHAT);
    assert!(!used[0].helper);

    let helper = chat.join("0-Look.jsonl");
    write(&helper, &[session(HELPER), omp("three", 0.0)]);
    let used = all(Provider::Omp, &helper);
    assert_eq!(used[0].conversation, CHAT);
    assert!(used[0].helper);
}

#[test]
fn reading_goes_on_where_it_stopped() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("rollout.jsonl");
    write(
        &path,
        &[
            codex_meta(CHAT, CHAT, json!("cli")),
            codex_turn("gpt-6.3-astra"),
            codex_count([1_000, 600, 50], [1_000, 600, 50]),
        ],
    );
    let whole = std::fs::metadata(&path).unwrap().len();
    // A record still being written waits for its end.
    let next = codex_count([1_500, 900, 60], [500, 300, 10]).to_string();
    let (half, rest) = next.split_at(next.len() / 2);
    let mut file = File::options().append(true).open(&path).unwrap();
    file.write_all(half.as_bytes()).unwrap();
    let first = read(Provider::Codex, &path, &Place::default(), None);
    assert_eq!((first.used.len(), first.place.offset), (1, whole));

    writeln!(file, "{rest}").unwrap();
    // The place survives being stored.
    let place = postcard::to_stdvec(&first.place).unwrap();
    let place: Place = postcard::from_bytes(&place).unwrap();
    let second = read(Provider::Codex, &path, &place, None);
    assert_eq!(second.used.len(), 1);
    assert_eq!(second.used[0].tokens.output, 10);
    assert_eq!(second.used[0].model, "gpt-6.3-astra");
    assert_eq!(second.bytes, next.len() as u64 + 1);
    assert!(second.place.whole && !second.more);
}

#[test]
fn a_transcript_that_was_rewritten_is_read_from_its_start() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chat.jsonl");
    write(&path, &[claude("one", 1, 5), claude("two", 2, 5)]);
    let first = read(Provider::Claude, &path, &Place::default(), None);
    std::fs::remove_file(&path).unwrap();
    write(
        &path,
        &[
            claude("two", 2, 5),
            claude("six", 3, 5),
            claude("ten", 4, 5),
        ],
    );
    let second = read(Provider::Claude, &path, &first.place, None);
    assert_eq!(second.used.len(), 3);
}

#[test]
fn a_small_budget_takes_several_steps() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chat.jsonl");
    write(
        &path,
        &[
            claude("one", 1, 5),
            claude("two", 2, 5),
            claude("six", 3, 5),
        ],
    );
    let mut place = Place::default();
    let mut found = Vec::new();
    for expected in [true, true, false] {
        let step = step(
            Provider::Claude,
            &path,
            &place,
            1,
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(step.used.len(), 1);
        assert_eq!((step.more, step.place.whole), (expected, !expected));
        found.extend(step.used);
        place = step.place;
    }
    assert_eq!(found, all(Provider::Claude, &path));
}

#[test]
fn a_response_made_later_than_asked_for_is_left_for_the_next_read() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chat.jsonl");
    write(&path, &[claude("one", 1, 5), claude("two", 2, 6)]);
    let first = read(
        Provider::Claude,
        &path,
        &Place::default(),
        Some(1_796_119_201_500),
    );
    assert_eq!(first.used.len(), 1);
    assert_eq!(first.held_at_ms, Some(1_796_119_202_000));
    assert!(!first.more);
    let second = read(Provider::Claude, &path, &first.place, None);
    assert_eq!(second.used.len(), 1);
    assert_eq!(second.used[0].tokens.output, 6);
}

#[test]
fn a_claude_turn_counts_what_answered_its_prompt() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chat.jsonl");
    let asked = |uuid: &str| json!({"type":"user","uuid":uuid,"message":{"content":"Go on"}});
    let mut helper = claude("helper", 4, 1_000);
    helper["isSidechain"] = json!(true);
    // A record can name the prompt without being it.
    let mut child = claude("before", 1, 500);
    child["parentUuid"] = json!("second");
    write(
        &path,
        &[
            asked("first"),
            child,
            asked("second"),
            claude("m1", 2, 7),
            claude("m1", 2, 20),
            claude("m2", 3, 5),
            helper,
        ],
    );
    let turn = |prompt| claude_turn(&path, prompt, &AtomicBool::new(false));
    let used = turn("second").unwrap();
    assert_eq!((used.input_tokens, used.output_tokens), (20, 25));
    assert_eq!(used.context_tokens, 2_310);
    assert_eq!(turn("third"), None);
    write(&path, &[asked("third")]);
    assert_eq!(turn("third"), None, "nothing answered it");
}
