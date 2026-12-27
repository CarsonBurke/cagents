use super::*;
use std::io::Write;

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-000000000002";

struct Fixture {
    _root: tempfile::TempDir,
    launch: Launch,
    path: PathBuf,
    bytes: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        Self::of(
            130,
            |index| json!({"type":"user","message":{"role":"user","content":format!("Saved prompt {index}")}}),
        )
    }

    /// A conversation of `count` records, each `record` given its place in
    /// the chain.
    fn of(count: usize, record: impl Fn(usize) -> Value) -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("removed-project");
        std::fs::create_dir(&cwd).unwrap();
        let home = root.path().join("claude-home");
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let directory = home.join("projects").join(project);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{SESSION}.jsonl"));
        let mut bytes = Vec::new();
        for index in 0..count {
            let mut frame = record(index);
            frame["uuid"] = json!(format!("row-{index}"));
            frame["parentUuid"] = json!((index > 0).then(|| format!("row-{}", index - 1)));
            frame["sessionId"] = json!(SESSION);
            writeln!(bytes, "{frame}").unwrap();
        }
        std::fs::write(&path, &bytes).unwrap();
        std::fs::remove_dir(&cwd).unwrap();
        let launch = Launch {
            provider: Provider::Claude,
            session_id: Some(SESSION.into()),
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: cwd,
                environment: std::collections::BTreeMap::from([(
                    "CLAUDE_CONFIG_DIR".into(),
                    home.to_string_lossy().into_owned(),
                )]),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        Self {
            _root: root,
            launch,
            path,
            bytes,
        }
    }

    fn replace_session(&self) {
        let replacement = String::from_utf8(self.bytes.clone())
            .unwrap()
            .replace(SESSION, OTHER_SESSION);
        assert_eq!(replacement.len(), self.bytes.len());
        // Preserve the same inode, valid JSON and indexed offsets.
        std::fs::write(&self.path, replacement).unwrap();
    }
}

#[test]
fn initialize_refuses_history_whose_session_changed_after_open() {
    let fixture = Fixture::new();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    fixture.replace_session();
    let error = adapter
        .initialize()
        .expect_err("foreign history must not initialize");
    assert!(error.contains("session identity"), "{error}");
}

#[test]
fn earlier_history_refuses_changed_session_and_can_retry_the_original_source() {
    let fixture = Fixture::new();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    let initial = adapter.initialize().unwrap();
    assert!(initial.events.iter().any(
        |event| matches!(event, Event::History { items, has_earlier: true, .. } if items.len() == 100)
    ));
    fixture.replace_session();
    let error = adapter
        .command(Command::LoadEarlier)
        .expect_err("foreign older page must be refused");
    assert!(error.contains("session identity"), "{error}");
    std::fs::write(&fixture.path, &fixture.bytes).unwrap();
    let earlier = adapter.command(Command::LoadEarlier).unwrap();
    assert!(earlier.events.iter().any(
        |event| matches!(event, Event::History { items, has_earlier: false, .. } if items.len() == 30)
    ));
    assert!(earlier.events.iter().any(|event| matches!(event, Event::History { items, .. } if items.iter().any(|item| matches!(&item.content, ItemContent::Text { text, .. } if text == "Saved prompt 0")))));
}

#[test]
fn earlier_history_retry_matches_a_fresh_read_after_replay_fails() {
    let fixture = Fixture::of(103, |index| match index {
        0 => json!({"type":"user","message":{"role":"user","content":
            "<task-notification><task-id>worker</task-id><status>completed</status><summary>Agent finished</summary><result>Original report</result></task-notification>"}}),
        1 => {
            json!({"type":"user","isMeta":true,"origin":{"kind":"peer","senderTaskId":"worker","handback":true,"body":"Later hand-back"},
            "message":{"role":"user","content":"Later hand-back"}})
        }
        2 => json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"read","name":"Read","input":{"file_path":"/fixture"}}
        ]}}),
        _ => json!({"type":"user","message":{"role":"user","content":"Saved prompt"}}),
    });
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    adapter.initialize().unwrap();

    // Keep the indexed offsets valid. The malformed tool follows both
    // deliveries and has no result that would make it an indexed dependency.
    let damaged = String::from_utf8(fixture.bytes.clone())
        .unwrap()
        .replace("\"name\":\"Read\"", "\"name\":null  ");
    assert_eq!(damaged.len(), fixture.bytes.len());
    std::fs::write(&fixture.path, damaged).unwrap();
    let error = adapter.command(Command::LoadEarlier).unwrap_err();
    assert!(error.contains("missing name"), "{error}");

    std::fs::write(&fixture.path, &fixture.bytes).unwrap();
    let retry = adapter.command(Command::LoadEarlier).unwrap();
    let (_, mut fresh) = create(&fixture.launch).unwrap();
    fresh.initialize().unwrap();
    let first_read = fresh.command(Command::LoadEarlier).unwrap();
    let [Event::History { items, .. }] = first_read.events.as_slice() else {
        panic!("expected the repaired history page");
    };
    assert!(matches!(&items[0].content,
        ItemContent::Delivery { kind: DeliveryKind::Report, body, .. }
            if body == "Original report"
    ));
    assert_eq!(retry.events, first_read.events);
}

#[test]
fn initialize_refuses_a_changed_off_page_tool_dependency() {
    let mut fixture = Fixture::new();
    let mut frames: Vec<Value> = String::from_utf8(fixture.bytes.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    frames[0]["type"] = json!("assistant");
    frames[0]["message"] = json!({"role":"assistant","content":[{"type":"tool_use","id":"old-call","name":"Read","input":{"file_path":"/original"}}]});
    frames[129]["message"] = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"old-call","content":"original result"}]});
    fixture.bytes.clear();
    for frame in frames {
        writeln!(fixture.bytes, "{frame}").unwrap();
    }
    std::fs::write(&fixture.path, &fixture.bytes).unwrap();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    // The first record is outside the newest 100-row page, but its tool call
    // must be loaded to interpret the result in that page.
    let replacement =
        String::from_utf8(fixture.bytes.clone())
            .unwrap()
            .replacen(SESSION, OTHER_SESSION, 1);
    assert_eq!(replacement.len(), fixture.bytes.len());
    std::fs::write(&fixture.path, replacement).unwrap();
    let error = adapter
        .initialize()
        .expect_err("foreign off-page tool dependency must be refused");
    assert!(error.contains("session identity"), "{error}");
}

#[test]
fn legacy_history_without_record_session_ids_remains_readable() {
    let fixture = Fixture::new();
    let mut bytes = Vec::new();
    for line in String::from_utf8(fixture.bytes.clone()).unwrap().lines() {
        let mut frame: Value = serde_json::from_str(line).unwrap();
        frame.as_object_mut().unwrap().remove("sessionId");
        writeln!(bytes, "{frame}").unwrap();
    }
    std::fs::write(&fixture.path, bytes).unwrap();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    let initial = adapter.initialize().unwrap();
    assert!(initial.events.iter().any(
        |event| matches!(event, Event::History { items, has_earlier: true, .. } if items.len() == 100)
    ));
    let earlier = adapter.command(Command::LoadEarlier).unwrap();
    assert!(earlier.events.iter().any(
        |event| matches!(event, Event::History { items, has_earlier: false, .. } if items.len() == 30)
    ));
}

/// The size and the item counts of each page handed over, from the newest.
fn pages(adapter: &mut dyn Adapter) -> Vec<(usize, Option<u64>)> {
    let mut step = adapter.initialize().unwrap();
    let mut pages = Vec::new();
    loop {
        let (items, has_earlier, unfetched) = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::History {
                    items,
                    has_earlier,
                    unfetched,
                } => Some((items, has_earlier, unfetched)),
                _ => None,
            })
            .expect("each step hands over a page");
        pages.push((items.len(), unfetched));
        if !has_earlier {
            return pages;
        }
        step = adapter.command(Command::LoadEarlier).unwrap();
    }
}

/// Each page says how many items the transcript holds before it, so the
/// reader's scrollbar can stand for the whole conversation from the start.
/// Where every record is an item the count is exact.
#[test]
fn history_pages_count_the_items_before_them() {
    let fixture = Fixture::new();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    assert_eq!(pages(adapter.as_mut()), [(100, Some(30)), (30, Some(0))]);
}

/// Records hold items at different rates, as a tool's result joins its call
/// in one item. The count before a page is estimated at the rate of what was
/// handed over, and is exact once nothing is left.
#[test]
fn history_pages_estimate_the_items_before_them_at_the_rate_handed_over() {
    // A hundred prompts, then a hundred tool calls, each with its result.
    let fixture = Fixture::of(300, |index| match index {
        0..100 => {
            json!({"type":"user","message":{"role":"user","content":format!("Saved prompt {index}")}})
        }
        _ if index % 2 == 0 => json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":format!("call-{index}"),"name":"Read","input":{"file_path":"/f"}}
        ]}}),
        _ => json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":format!("call-{}", index - 1),"content":"read"}
        ]}}),
    });
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    assert_eq!(
        pages(adapter.as_mut()),
        [
            // 150 items are before the newest page: 100 prompts and 50 calls.
            // It held half an item a record, as its 200 records are thought to.
            (50, Some(100)),
            // 100 are before the next: so far a record has held half an item.
            (50, Some(50)),
            (100, Some(0)),
        ]
    );
}

#[test]
fn trailing_record_recovers_after_more_than_256_false_openers() {
    let mut line = b"cut record ".to_vec();
    line.extend(std::iter::repeat_n(b'{', 300));
    let offset = line.len();
    line.extend_from_slice(br#"{"type":"user","uuid":"recovered","message":{"content":"kept"}}"#);
    let (found, record) =
        trailing_record(&line).expect("the complete trailing record is recoverable");
    assert_eq!(found, offset);
    assert_eq!(record["uuid"], "recovered");
}

#[test]
fn trailing_record_respects_quoted_braces_escapes_and_arbitrary_damaged_prefixes() {
    let tail = serde_json::to_vec(&json!({"type":"user","uuid":"tail","message":{"content":"braces {} and quote \\\" and \\\\"}})).unwrap();
    let alphabet = b"{}[]\\\" abcdef:012,";
    let mut seed = 37_u64;
    for length in 0..512 {
        let mut line = "damaged λ ".as_bytes().to_vec();
        for _ in 0..length % 97 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            line.push(alphabet[seed as usize % alphabet.len()]);
        }
        let offset = line.len();
        line.extend_from_slice(&tail);
        line.extend_from_slice(b" \r\n");
        let (found, record) = trailing_record(&line).expect("valid trailing record");
        assert_eq!(found, offset);
        assert_eq!(record["uuid"], "tail");
    }
}

#[test]
#[ignore = "30 MiB damaged-line workload; run explicitly on fw16 for before/after measurements"]
fn measure_trailing_record_damaged_line_recovery() {
    use std::time::Instant;
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    for valid_tail in [false, true] {
        let mut line = b"cut ".to_vec();
        for _ in 0..100 {
            line.extend_from_slice(br#"{"payload":"#);
        }
        line.push(b'"');
        line.extend(std::iter::repeat_n(b'x', MAX_PAYLOAD - 2048));
        if valid_tail {
            line.extend_from_slice(
                br#"{"type":"user","uuid":"tail","message":{"content":"kept"}}"#,
            );
        } else {
            line.push(b'}');
        }
        assert!(line.len() <= MAX_PAYLOAD);
        let mut samples = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            let recovered = trailing_record(std::hint::black_box(&line));
            samples.push(start.elapsed().as_micros());
            assert_eq!(recovered.is_some(), valid_tail);
        }
        let mut sorted = samples.clone();
        sorted.sort_unstable();
        eprintln!(
            "recovery-measure host={} bytes={} nested_prefixes=100 valid_tail={} samples_us={:?} median_us={}",
            host.trim(),
            line.len(),
            valid_tail,
            samples,
            sorted[1]
        );
    }
}

#[test]
fn a_reopened_conversation_works_to_the_last_to_do_list_it_wrote() {
    let todos = |states: [&str; 2]| {
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":format!("todo-{}", states.join("-")),"name":"TodoWrite","input":{"todos":[
                {"content":"Reproduce the race","status":states[0],"activeForm":"Reproducing the race"},
                {"content":"Hold the lock","status":states[1],"activeForm":"Holding the lock"}
            ]}}
        ]}})
    };
    let taken = |states: [&str; 2]| {
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":format!("todo-{}", states.join("-")),"content":"Todos have been modified successfully."}
        ]}})
    };
    let fixture = Fixture::of(5, |index| match index {
        0 => json!({"type":"user","message":{"role":"user","content":"Fix the race"}}),
        1 => todos(["in_progress", "pending"]),
        2 => taken(["in_progress", "pending"]),
        3 => todos(["completed", "in_progress"]),
        _ => taken(["completed", "in_progress"]),
    });
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    let initial = adapter.initialize().unwrap();
    let plans: Vec<_> = initial
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Plan { steps } => Some(steps),
            _ => None,
        })
        .collect();
    assert_eq!(
        plans,
        [&vec![
            chat::PlanStep {
                text: "Reproduce the race".into(),
                status: chat::PlanState::Done,
            },
            chat::PlanStep {
                text: "Hold the lock".into(),
                status: chat::PlanState::Active,
            },
        ]]
    );
}

#[test]
fn a_reopened_conversation_restores_tasks_created_before_the_newest_page() {
    let task_create = |id: &str, subject: &str| {
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":"TaskCreate","input":{"subject":subject}}
        ]}})
    };
    let task_created = |id: &str, task_id: &str, subject: &str| {
        json!({
            "type":"user",
            "toolUseResult":{"task":{"id":task_id,"subject":subject}},
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":id,"content":format!("Task #{task_id} created successfully: {subject}")}
            ]}
        })
    };
    let task_update = |id: &str, task_id: &str, status: &str| {
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":"TaskUpdate","input":{"taskId":task_id,"status":status}}
        ]}})
    };
    let task_updated = |id: &str, task_id: &str| {
        json!({
            "type":"user",
            "toolUseResult":{"success":true,"taskId":task_id},
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":id,"content":format!("Updated task #{task_id}")}
            ]}
        })
    };
    // Put >100 filler messages between the TaskCreate calls (page 1) and the
    // newest page (page 2) so page_for_start loads only the newest 100 links.
    let filler_count = 110;
    let total = 5 + filler_count + 2;
    let fixture = Fixture::of(total, |index| match index {
        0 => json!({"type":"user","message":{"role":"user","content":"Plan the work"}}),
        1 => task_create("tc-1", "Inspect the index"),
        2 => task_created("tc-1", "1", "Inspect the index"),
        3 => task_create("tc-2", "Update tests"),
        4 => task_created("tc-2", "2", "Update tests"),
        i if i == total - 2 => task_update("tu-1", "1", "completed"),
        i if i == total - 1 => task_updated("tu-1", "1"),
        i if i % 2 == 1 => {
            json!({"type":"assistant","message":{"role":"assistant","content":format!("Step {i}")}})
        }
        i => json!({"type":"user","message":{"role":"user","content":format!("Continue {i}")}}),
    });
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    let initial = adapter.initialize().unwrap();
    let plans: Vec<_> = initial
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Plan { steps } => Some(steps),
            _ => None,
        })
        .collect();
    assert_eq!(
        plans,
        [&vec![
            chat::PlanStep {
                text: "Inspect the index".into(),
                status: chat::PlanState::Done,
            },
            chat::PlanStep {
                text: "Update tests".into(),
                status: chat::PlanState::Pending,
            },
        ]]
    );
    // A subsequent live TaskUpdate after reopen still knows task #2 from page 1.
    let mut live_update = task_update("tu-2", "2", "in_progress");
    live_update["uuid"] = json!("live-update-1");
    let live_call = adapter.receive(live_update).unwrap();
    assert!(
        live_call
            .events
            .iter()
            .all(|e| !matches!(e, Event::Plan { .. }))
    );
    let mut live_updated = task_updated("tu-2", "2");
    live_updated["uuid"] = json!("live-updated-1");
    let live_result = adapter.receive(live_updated).unwrap();
    let live_plans: Vec<_> = live_result
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Plan { steps } => Some(steps),
            _ => None,
        })
        .collect();
    assert_eq!(
        live_plans,
        [&vec![
            chat::PlanStep {
                text: "Inspect the index".into(),
                status: chat::PlanState::Done,
            },
            chat::PlanStep {
                text: "Update tests".into(),
                status: chat::PlanState::Active,
            },
        ]]
    );
}

#[test]
fn a_reopened_conversation_keeps_an_earlier_page_plan_when_the_newest_page_has_none() {
    // One long turn: the plan is written before the newest page, and the
    // page is the same turn's work, with no prompt of the person's.
    let opened_plans = |later: Option<(usize, Value)>| {
        let total = 114;
        let fixture = Fixture::of(total, |index| match index {
            0 => json!({"type":"user","message":{"role":"user","content":"Track tasks"}}),
            1 => json!({"type":"assistant","message":{"role":"assistant","content":[
                {"type":"tool_use","id":"todo-1","name":"TodoWrite","input":{"todos":[
                    {"content":"Land the fix","status":"in_progress"}
                ]}}
            ]}}),
            2 => json!({"type":"user","message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"todo-1","content":"Todos have been modified successfully."}
            ]}}),
            i if later.as_ref().is_some_and(|(at, _)| *at == i) => {
                later.as_ref().unwrap().1.clone()
            }
            i => {
                json!({"type":"assistant","message":{"role":"assistant","content":format!("Work {i}")}})
            }
        });
        let (_, mut adapter) = create(&fixture.launch).unwrap();
        let initial = adapter.initialize().unwrap();
        initial
            .events
            .into_iter()
            .filter_map(|event| match event {
                Event::Plan { steps } => Some(steps),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        opened_plans(None),
        [vec![chat::PlanStep {
            text: "Land the fix".into(),
            status: chat::PlanState::Active,
        }]]
    );
    // A prompt after it started a turn that ended without touching the
    // plan, which put it away.
    let thanks = json!({"type":"user","message":{"role":"user","content":"Thanks"}});
    assert_eq!(
        opened_plans(Some((113, thanks))),
        Vec::<Vec<chat::PlanStep>>::new()
    );
    // So did a scheduled one, though its prompt is never shown and came
    // before the page.
    let scheduled = json!({"type":"user","isMeta":true,"promptSource":"system",
        "message":{"role":"user","content":"Check again"}
    });
    assert_eq!(
        opened_plans(Some((5, scheduled))),
        Vec::<Vec<chat::PlanStep>>::new()
    );
}

#[test]
fn a_reopened_conversation_pins_only_a_plan_its_last_turn_changed() {
    let opened_plans = |records: Vec<Value>| {
        let fixture = Fixture::of(records.len(), |index| records[index].clone());
        let (_, mut adapter) = create(&fixture.launch).unwrap();
        adapter
            .initialize()
            .unwrap()
            .events
            .into_iter()
            .filter_map(|event| match event {
                Event::Plan { steps } => Some(steps),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let prompt = |text: &str| json!({"type":"user","message":{"role":"user","content":text}});
    let todo = |id: &str, status: &str| {
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":"TodoWrite","input":{"todos":[
                {"content":"Land the fix","status":status}
            ]}}
        ]}})
    };
    let written = |id: &str| {
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":"Todos have been modified successfully."}
        ]}})
    };
    let answer =
        |text: &str| json!({"type":"assistant","message":{"role":"assistant","content":text}});
    let landed = vec![chat::PlanStep {
        text: "Land the fix".into(),
        status: chat::PlanState::Done,
    }];
    // The last turn finished the plan: it stays pinned until the next turn.
    assert_eq!(
        opened_plans(vec![
            prompt("Land it"),
            todo("t-1", "in_progress"),
            written("t-1"),
            todo("t-2", "completed"),
            written("t-2"),
            answer("Landed"),
        ]),
        std::slice::from_ref(&landed)
    );
    // A later turn left it alone, so it was put away when that turn ended.
    assert_eq!(
        opened_plans(vec![
            prompt("Land it"),
            todo("t-1", "completed"),
            written("t-1"),
            answer("Landed"),
            prompt("Thanks"),
            answer("You're welcome"),
        ]),
        Vec::<Vec<chat::PlanStep>>::new()
    );
    // Taken up again in the last turn, it is pinned as that turn left it.
    assert_eq!(
        opened_plans(vec![
            prompt("Land it"),
            todo("t-1", "in_progress"),
            written("t-1"),
            answer("Paused"),
            prompt("Go on"),
            todo("t-2", "completed"),
            written("t-2"),
            answer("Landed"),
        ]),
        std::slice::from_ref(&landed)
    );
    // Stopping the turn, or a compaction in the middle of it, starts no
    // other one.
    let stopped = json!({"type":"user","message":{"role":"user","content":[
        {"type":"text","text":"[Request interrupted by user]"}
    ]}});
    let compacted = json!({"type":"user","isCompactSummary":true,"message":{
        "role":"user","content":"This session is being continued"
    }});
    // Nor does a notification that reached it while it worked.
    let attached = json!({"type":"attachment","attachment":{"type":"queued_command",
        "commandMode":"task-notification","prompt":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>"
    }});
    for later in [
        vec![stopped],
        vec![compacted, answer("Still going")],
        vec![attached, answer("Noted")],
    ] {
        let mut records = vec![prompt("Land it"), todo("t-1", "completed"), written("t-1")];
        records.extend(later);
        assert_eq!(opened_plans(records), std::slice::from_ref(&landed));
    }
    // What woke the agent once it was idle did, though nobody wrote.
    let notified = json!({"type":"user","promptSource":"system",
        "origin":{"kind":"task-notification"},
        "message":{"role":"user","content":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>"}
    });
    let scheduled = json!({"type":"user","isMeta":true,"promptSource":"system",
        "message":{"role":"user","content":"Check again"}
    });
    for woke in [notified, scheduled] {
        assert_eq!(
            opened_plans(vec![
                prompt("Land it"),
                todo("t-1", "completed"),
                written("t-1"),
                answer("Landed"),
                woke,
                answer("Nothing else to do"),
            ]),
            Vec::<Vec<chat::PlanStep>>::new()
        );
    }
    // The same plan written again is no change, as it is none live.
    assert_eq!(
        opened_plans(vec![
            prompt("Land it"),
            todo("t-1", "completed"),
            written("t-1"),
            answer("Landed"),
            prompt("Thanks"),
            todo("t-2", "completed"),
            written("t-2"),
        ]),
        Vec::<Vec<chat::PlanStep>>::new()
    );
}

/// Claude Code links a record to the one written before it and a result to its
/// own call, so of several calls made together the newest record leads back to
/// only some, and to fewer of their results.
#[test]
fn tasks_created_together_before_the_newest_page_are_all_restored() {
    let fixture = Fixture::of(
        1,
        |_| json!({"type":"user","message":{"role":"user","content":"placeholder"}}),
    );
    let call = |uuid: &str, parent: &str, message: &str, task: &str| {
        json!({"type":"assistant","uuid":uuid,"parentUuid":parent,"sessionId":SESSION,
        "message":{"id":message,"role":"assistant","content":[
            {"type":"tool_use","id":format!("tool-{task}"),"name":"TaskCreate",
                "input":{"subject":format!("Task {task}")}}
        ]}})
    };
    let result = |parent: &str, task: &str| {
        json!({"type":"user","uuid":format!("result-{task}"),"parentUuid":parent,
        "sessionId":SESSION,
        "toolUseResult":{"task":{"id":task,"subject":format!("Task {task}")}},
        "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":format!("tool-{task}"),
                "content":format!("Task #{task} created successfully: Task {task}")}
        ]}})
    };
    let together = [
        call("call-1", "root", "msg", "1"),
        call("call-2", "call-1", "msg", "2"),
        call("call-3", "call-2", "msg", "3"),
        result("call-1", "1"),
        result("call-2", "2"),
        result("call-3", "3"),
    ];
    let one_back_early = [
        call("call-1", "root", "msg", "1"),
        call("call-2", "call-1", "msg", "2"),
        result("call-1", "1"),
        call("call-3", "result-1", "msg", "3"),
        result("call-2", "2"),
        result("call-3", "3"),
    ];
    for calls in [together, one_back_early] {
        let mut lines = vec![
            json!({"type":"user","uuid":"root","parentUuid":null,"sessionId":SESSION,
                "message":{"role":"user","content":"Start"}}),
            call("abandoned", "root", "msg-abandoned", "9"),
            result("abandoned", "9"),
        ];
        lines.extend(calls);
        let mut parent = "result-3".to_owned();
        for index in 0..110 {
            let uuid = format!("fill-{index}");
            lines.push(
                json!({"type":"assistant","uuid":uuid,"parentUuid":parent,"sessionId":SESSION,
                "message":{"role":"assistant","content":format!("Work {index}")}}),
            );
            parent = uuid;
        }
        std::fs::write(
            &fixture.path,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let (_, mut adapter) = create(&fixture.launch).unwrap();
        let initial = adapter.initialize().unwrap();
        let plans: Vec<Vec<_>> = initial
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Plan { steps } => {
                    Some(steps.iter().map(|step| step.text.as_str()).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(plans, [["Task 1", "Task 2", "Task 3"]]);
    }
}

#[test]
fn abandoned_branch_plan_calls_and_reused_tool_ids_do_not_leak_into_active_branch() {
    let fixture = Fixture::of(
        1,
        |_| json!({"type":"user","message":{"role":"user","content":"placeholder"}}),
    );
    let mut lines = Vec::new();
    let mut push = |uuid: &str, parent: Option<&str>, mut record: Value| {
        record["uuid"] = json!(uuid);
        record["parentUuid"] = match parent {
            Some(parent) => json!(parent),
            None => Value::Null,
        };
        record["sessionId"] = json!(SESSION);
        lines.push(record.to_string());
    };
    push(
        "root",
        None,
        json!({"type":"user","message":{"role":"user","content":"Start"}}),
    );
    // Abandoned branch with BOTH a settled TodoWrite and an unsettled TodoWrite
    // reusing tool_use_id "t-reuse".
    push(
        "abandoned-1",
        Some("root"),
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"t-abandoned","name":"TodoWrite","input":{"todos":[
                {"content":"Ghost task","status":"in_progress"}
            ]}},
            {"type":"tool_use","id":"t-reuse","name":"TodoWrite","input":{"todos":[
                {"content":"Colliding ghost","status":"pending"}
            ]}}
        ]}}),
    );
    push(
        "abandoned-2",
        Some("abandoned-1"),
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t-abandoned","content":"ok"}
        ]}}),
    );
    // Active branch starts at root, creates real task on page 1, has >100
    // filler records, and reuses tool_use_id "t-reuse" for a Read tool on
    // page 2. The filler is the agent's own, so the plan stays its last
    // turn's and is pinned on reopen.
    push(
        "active-1",
        Some("root"),
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"tc-real","name":"TaskCreate","input":{"subject":"Real task"}}
        ]}}),
    );
    push(
        "active-2",
        Some("active-1"),
        json!({
            "type":"user",
            "toolUseResult":{"task":{"id":"1","subject":"Real task"}},
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"tc-real","content":"Task #1 created successfully: Real task"}
            ]}
        }),
    );
    let mut prev = "active-2".to_owned();
    for i in 0..110 {
        let u = format!("fill-{i}");
        push(
            &u,
            Some(&prev),
            json!({"type":"assistant","message":{"role":"assistant","content":format!("Work {i}")}}),
        );
        prev = u;
    }
    push(
        "active-read-call",
        Some(&prev),
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"t-reuse","name":"Read","input":{"file_path":"README.md"}}
        ]}}),
    );
    push(
        "active-read-result",
        Some("active-read-call"),
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t-reuse","content":"readme contents"}
        ]}}),
    );
    std::fs::write(&fixture.path, lines.join("\n") + "\n").unwrap();
    let (_, mut adapter) = create(&fixture.launch).unwrap();
    let initial = adapter.initialize().unwrap();
    let plans: Vec<_> = initial
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Plan { steps } => Some(steps),
            _ => None,
        })
        .collect();
    assert_eq!(
        plans,
        [&vec![chat::PlanStep {
            text: "Real task".into(),
            status: chat::PlanState::Pending,
        }]]
    );
}

/// A long conversation of one turn, whose plan and first agent are at its
/// start.
fn long_conversation() -> Fixture {
    let agent = |id: &str| {
        json!({"type":"assistant","message":{"id":id,"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":"Agent","input":{"description":format!("Review {id}")}}
        ]}})
    };
    let reviewed = |id: &str, address: &str| {
        json!({"type":"user","toolUseResult":{"agentId":address},"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":"Reviewed"}
        ]}})
    };
    Fixture::of(620, move |index| match index {
        0 => {
            json!({"type":"user","message":{"role":"user","content":"Speed up the opening of long chats"}})
        }
        1 => json!({"type":"assistant","message":{"id":"message-1","role":"assistant","content":[
            {"type":"tool_use","id":"todo","name":"TodoWrite","input":{"todos":[
                {"content":"Land the fix","status":"in_progress"}
            ]}}
        ]}}),
        2 => json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"todo","content":"Todos have been modified successfully."}
        ]}}),
        3 => agent("early"),
        4 => reviewed("early", "a0000000000000001"),
        600 => agent("late"),
        601 => reviewed("late", "a0000000000000002"),
        // Every page has a call whose result follows it.
        i if i % 10 == 5 => {
            json!({"type":"assistant","message":{"id":format!("message-{i}"),"role":"assistant","content":[
                {"type":"tool_use","id":format!("call-{i}"),"name":"Bash","input":{"command":format!("make {i}")}}
            ]}})
        }
        i if i % 10 == 6 => json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":format!("call-{}", i - 1),"content":format!("Built {i}")}
        ]}}),
        i => {
            json!({"type":"assistant","message":{"id":format!("message-{i}"),"role":"assistant","content":[{"type":"text","text":format!("Work {i}")}]}})
        }
    })
}

/// What `adapter` says once an earlier page is no longer on its way.
fn arrived(adapter: &mut dyn Adapter) -> Step {
    crate::test_timing::wait_for("the rest of the transcript", || {
        adapter
            .refresh_metadata()
            .filter(|step| step.events.contains(&Event::HistoryLoading(false)))
    })
}

/// The earlier page `adapter` hands over, once it has read what it needs.
fn earlier(adapter: &mut dyn Adapter) -> Result<Step, String> {
    let asked = adapter.command(Command::LoadEarlier)?;
    if !asked.events.contains(&Event::HistoryLoading(true)) {
        return Ok(asked);
    }
    assert_eq!(asked.events.len(), 1, "it only says that it is loading");
    let mut read = arrived(adapter);
    read.events
        .retain(|event| *event != Event::HistoryLoading(false));
    match read.events.pop() {
        Some(Event::HistoryError(error)) => Err(error),
        last => {
            read.events.extend(last);
            Ok(read)
        }
    }
}

/// The rows of each page a reader hands over, from the newest to the oldest,
/// and everything else it says about the conversation.
fn read_to_the_start(adapter: &mut dyn Adapter) -> (Vec<Vec<Item>>, Vec<Event>) {
    let (mut pages, mut about) = (Vec::new(), Vec::new());
    let mut step = adapter.initialize().unwrap();
    loop {
        let mut more = None;
        for event in step.events {
            match event {
                Event::History {
                    items,
                    has_earlier,
                    unfetched,
                } => {
                    assert_eq!(unfetched.unwrap() > 0, has_earlier);
                    pages.push(items);
                    more = Some(has_earlier);
                }
                event => about.push(event),
            }
        }
        if !more.expect("each step hands over a page") {
            return (pages, about);
        }
        step = earlier(adapter).unwrap();
    }
}

fn opened_from_its_end(fixture: &Fixture) -> Box<dyn Adapter> {
    let quarter = fixture.bytes.len() as u64 / 4;
    create_history_page(&fixture.launch, quarter).unwrap().1
}

#[test]
fn a_conversation_opened_from_its_end_pages_back_to_its_start() {
    let fixture = long_conversation();
    let mut whole = create_history_for_start(&fixture.launch).unwrap().1;
    let (expected, _) = read_to_the_start(whole.as_mut());
    assert!(expected.len() > 4, "{} pages", expected.len());

    let mut page = opened_from_its_end(&fixture);
    let (pages, _) = read_to_the_start(page.as_mut());
    assert_eq!(pages, expected);
    // It is at the start now, as the whole reader is.
    let again = page.command(Command::LoadEarlier).unwrap();
    let expected = whole.command(Command::LoadEarlier).unwrap();
    assert_eq!(
        format!("{:?}", again.events),
        format!("{:?}", expected.events)
    );
}

#[test]
fn what_only_all_of_a_conversation_says_comes_with_its_earlier_pages() {
    let fixture = long_conversation();
    let count = |events: &[Event], wanted: fn(&Event) -> bool| {
        events.iter().filter(|event| wanted(event)).count()
    };
    let plan: fn(&Event) -> bool = |event| matches!(event, Event::Plan { .. });
    let title: fn(&Event) -> bool = |event| matches!(event, Event::OpeningTitle(_));
    let early: fn(&Event) -> bool =
        |event| matches!(event, Event::AgentAddress(address) if address.subagent == "early");
    let late: fn(&Event) -> bool =
        |event| matches!(event, Event::AgentAddress(address) if address.subagent == "late");

    let mut page = opened_from_its_end(&fixture);
    let opened = page.initialize().unwrap().events;
    assert_eq!(
        [plan, title, early, late].map(|of| count(&opened, of)),
        [0, 0, 0, 1]
    );

    let mut page = opened_from_its_end(&fixture);
    let (_, about) = read_to_the_start(page.as_mut());
    assert_eq!(
        [plan, title, early, late].map(|of| count(&about, of)),
        [1, 1, 1, 1]
    );
    // It is still a page to read, and says so once.
    assert_eq!(
        count(&about, |event| matches!(event, Event::Exited { .. })),
        1
    );
}

#[test]
fn what_claude_wrote_after_a_conversation_opened_stays_out_of_its_earlier_pages() {
    let fixture = long_conversation();
    let mut whole = create_history_for_start(&fixture.launch).unwrap().1;
    let (expected, _) = read_to_the_start(whole.as_mut());

    let mut page = opened_from_its_end(&fixture);
    let mut file = std::fs::File::options()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    for index in 0..150 {
        let parent = if index == 0 {
            "row-619".to_owned()
        } else {
            format!("later-{}", index - 1)
        };
        writeln!(
            file,
            "{}",
            json!({"type":"assistant","uuid":format!("later-{index}"),"parentUuid":parent,
                "sessionId":SESSION,"message":{"role":"assistant","content":format!("Later {index}")}})
        )
        .unwrap();
    }
    assert_eq!(read_to_the_start(page.as_mut()).0, expected);
}

#[test]
fn a_page_nobody_asked_for_never_reads_the_rest_of_a_conversation() {
    let fixture = long_conversation();
    let mut whole = create_history_for_start(&fixture.launch).unwrap().1;
    let (expected, _) = read_to_the_start(whole.as_mut());

    let mut page = opened_from_its_end(&fixture);
    let rows = |step: Step| {
        step.events
            .into_iter()
            .find_map(|event| match event {
                Event::History { items, .. } => Some(items),
                _ => None,
            })
            .unwrap()
    };
    let mut pages = vec![rows(page.initialize().unwrap())];
    while let Some(step) = page.fill_earlier().unwrap() {
        pages.push(rows(step));
    }
    assert!(pages.len() < expected.len());
    assert!(page.fill_earlier().unwrap().is_none());
    // Someone pages back, and it goes on from there.
    pages.push(rows(earlier(page.as_mut()).unwrap()));
    assert_eq!(pages, expected[..pages.len()]);
    // From then on a page is only a page.
    pages.push(rows(page.fill_earlier().unwrap().unwrap()));
    assert_eq!(pages, expected[..pages.len()]);
}

#[test]
fn a_page_on_its_way_is_not_read_twice() {
    let fixture = long_conversation();
    let mut page = opened_from_its_end(&fixture);
    page.initialize().unwrap();
    while page.fill_earlier().unwrap().is_some() {}
    let asked = page.command(Command::LoadEarlier).unwrap();
    assert_eq!(asked.events, [Event::HistoryLoading(true)]);
    assert!(page.metadata_wake().is_some());
    // Asked again before it has come.
    assert!(
        page.command(Command::LoadEarlier)
            .unwrap()
            .events
            .is_empty()
    );
    assert!(page.fill_earlier().unwrap().is_none());
    let read = arrived(page.as_mut());
    let pages = read
        .events
        .iter()
        .filter(|event| matches!(event, Event::History { .. }))
        .count();
    assert_eq!(pages, 1);
    assert_eq!(read.events.last(), Some(&Event::HistoryLoading(false)));
}

#[test]
fn a_rest_that_cannot_be_read_is_asked_for_again() {
    let fixture = long_conversation();
    let mut whole = create_history_for_start(&fixture.launch).unwrap().1;
    let (expected, _) = read_to_the_start(whole.as_mut());

    let mut page = opened_from_its_end(&fixture);
    page.initialize().unwrap();
    // Shorter than it was when the page opened.
    let file = std::fs::File::options()
        .write(true)
        .open(&fixture.path)
        .unwrap();
    file.set_len(fixture.bytes.len() as u64 / 2).unwrap();
    earlier(page.as_mut()).unwrap_err();
    std::fs::write(&fixture.path, &fixture.bytes).unwrap();
    let mut pages = Vec::new();
    loop {
        let step = earlier(page.as_mut()).unwrap();
        let Some((items, has_earlier)) = step.events.into_iter().find_map(|event| match event {
            Event::History {
                items, has_earlier, ..
            } => Some((items, has_earlier)),
            _ => None,
        }) else {
            panic!("no page");
        };
        pages.push(items);
        if !has_earlier {
            break;
        }
    }
    assert_eq!(pages, expected[1..]);
}

/// A conversation opened from its end learns of more lost messages once the
/// rest is read. Each that no gap marks is counted by then, in one notice.
#[test]
fn lost_messages_without_a_gap_are_counted_once_the_rest_is_read() {
    let nowhere = r#"{"parentU"#;
    let after = |parent: &str| {
        format!(
            r#"{{"parentUuid":"{parent}","isSidechain":false,"message":{{"role":"assistant","content":"Lo"#
        )
    };
    let (here, long_ago) = (after("row-610"), after("row-20"));
    let one = "One saved message could not be read";
    let two = "2 saved messages could not be read";
    // What is lost early and late, what is said on opening, whether a gap
    // shows then, and what is said at the end.
    for (early, late, opened, gap, read) in [
        (Some(nowhere), Some(here.as_str()), None, true, Some(one)),
        (None, Some(here.as_str()), None, true, None),
        (Some(nowhere), Some(nowhere), Some(one), false, Some(two)),
        (None, Some(nowhere), Some(one), false, Some(one)),
        // Only the rest tells where this one was, among rows already shown.
        (None, Some(long_ago.as_str()), None, false, Some(one)),
    ] {
        let case = format!("{early:?} {late:?}");
        let fixture = long_conversation();
        let text = String::from_utf8(fixture.bytes.clone()).unwrap();
        let mut lines = text.lines().collect::<Vec<_>>();
        // The later first, so that the earlier moves nothing.
        lines.splice(611..611, late);
        lines.splice(101..101, early);
        std::fs::write(&fixture.path, lines.join("\n") + "\n").unwrap();

        let mut page = opened_from_its_end(&fixture);
        let mut resident = crate::chat::runtime::history_test::HistoryHarness::default();
        let said = |items: &[Item]| {
            let words = |id: &str| {
                items
                    .iter()
                    .filter(|item| item.id.starts_with(id))
                    .map(|item| match &item.content {
                        ItemContent::Delivery { summary, body, .. } => format!("{summary}: {body}"),
                        _ => panic!("{case}: {item:?}"),
                    })
                    .collect::<Vec<_>>()
            };
            (
                words("history-notice:Some saved messages"),
                words("history-gap:").len(),
            )
        };
        let check = |items: &[Item], expected: Option<&str>| {
            let (notices, gaps) = said(items);
            assert_eq!(notices.len(), usize::from(expected.is_some()), "{case}");
            if let (Some(notice), Some(expected)) = (notices.first(), expected) {
                assert!(notice.contains(expected), "{case}: {notice}");
            }
            assert_eq!(gaps, usize::from(gap), "{case}");
        };
        resident.apply_step(page.initialize().unwrap());
        check(&resident.items(), opened);
        loop {
            let step = earlier(page.as_mut()).unwrap();
            let more = step.events.iter().any(|event| {
                matches!(
                    event,
                    Event::History {
                        has_earlier: true,
                        ..
                    }
                )
            });
            resident.apply_step(step);
            if !more {
                break;
            }
        }
        check(&resident.items(), read);
    }
}

/// A reader asked for no more than the end, as one that only looks for the
/// last answer, still refuses what comes before it.
#[test]
fn a_reader_of_only_the_end_refuses_what_comes_before_it() {
    let fixture = long_conversation();
    let quarter = fixture.bytes.len() as u64 / 4;
    let mut ending = create_history_pages(&fixture.launch, Some(quarter))
        .unwrap()
        .1;
    ending.initialize().unwrap();
    let error = loop {
        if let Err(error) = ending.command(Command::LoadEarlier) {
            break error;
        }
    };
    assert_eq!(error, history::BEFORE_ENDING);
}

/// Finding the saved title reads the whole transcript, which a reader that only
/// shows pages must not wait for.
#[test]
fn a_reader_of_only_pages_does_not_look_for_the_title() {
    let fixture = long_conversation();
    let mut file = std::fs::File::options()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"custom-title","sessionId":SESSION,"customTitle":"Named by hand",
            "cwd":fixture.launch.recipe.working_directory})
    )
    .unwrap();
    let opened = |(_, mut adapter): (ProcessSpec, Box<dyn Adapter>)| {
        let events = adapter.initialize().unwrap().events;
        let title = events.iter().find_map(|event| match event {
            Event::Session { title, .. } => title.clone(),
            _ => None,
        });
        let page = events.into_iter().find_map(|event| match event {
            Event::History { items, .. } => Some(items),
            _ => None,
        });
        (title, page.unwrap())
    };
    let (title, page) = opened(create_history_for_start(&fixture.launch).unwrap());
    assert_eq!(title.as_deref(), Some("Named by hand"));
    let quarter = fixture.bytes.len() as u64 / 4;
    for ending in [None, Some(quarter)] {
        let pages = create_history_pages(&fixture.launch, ending).unwrap();
        assert_eq!(opened(pages), (None, page.clone()), "{ending:?}");
    }
}
