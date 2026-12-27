use super::super::*;
use crate::chat::protocol::{SetupError, TransportSpec};

#[test]
fn history_pages_one_large_record_without_losing_earlier_messages() {
    let id = "00000000-0000-4000-8000-000000000001";
    let mut file = tempfile::tempfile().unwrap();
    for value in [
        json!({"type":"user","uuid":"earlier","parentUuid":null,"sessionId":id,"message":{"content":"Earlier"}}),
        json!({"type":"assistant","uuid":"large","parentUuid":"earlier","sessionId":id,"message":{"content":"x".repeat(5 * 1024 * 1024)}}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    let page = history.page().unwrap();
    assert_eq!(
        page.iter()
            .map(|value| value["uuid"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["large"]
    );
    assert_eq!(history.offset, 1);
    assert_eq!(history.page().unwrap()[0]["uuid"], "earlier");
    assert_eq!(history.offset, 0);
}

/// A record a crash cut short, or one too large to show, used to make
/// the whole conversation unresumable. Each is skipped, and the
/// conversation reads on across it, from its first message to its last.
#[test]
fn skipped_records_do_not_cut_the_conversation_short() {
    let id = "00000000-0000-4000-8000-000000000001";
    let record = |uuid: &str, parent: Option<&str>, kind: &str, content: Value| json!({"type":kind,"uuid":uuid,"parentUuid":parent,"sessionId":id,"message":{"content":content}});
    let mut file = tempfile::tempfile().unwrap();
    writeln!(file, "{}", record("first", None, "user", json!("First"))).unwrap();
    // Cut short mid-record by a crash. Claude Code resumed from the last
    // record it could read and appended the next one to the same line.
    writeln!(
        file,
        "{{\"parentUuid\":\"first\",\"isSidechain\":false,\"message\":{{\"content\":\"lo{}",
        record("second", Some("first"), "assistant", json!("Second"))
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        record("third", Some("second"), "user", json!("Third"))
    )
    .unwrap();
    // Intact, but too large to show; the next message follows from it.
    writeln!(
        file,
        "{}",
        record(
            "huge",
            Some("third"),
            "assistant",
            json!("x".repeat(MAX_PAYLOAD + 10))
        )
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        record("fourth", Some("huge"), "user", json!("Fourth"))
    )
    .unwrap();
    // Cut short with its line ended; the next message follows from it.
    writeln!(
        file,
        "{{\"type\":\"assistant\",\"uuid\":\"lost\",\"parentUuid\":\"fourth\""
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        record("fifth", Some("lost"), "user", json!("Fifth"))
    )
    .unwrap();
    // Still being written by a conversation open elsewhere.
    write!(file, "{{\"type\":\"assistant\",\"uuid\":\"pend").unwrap();
    file.rewind().unwrap();
    let mut history = History::index(file, id).unwrap();
    assert_eq!(lost(&history), (2, 1));
    assert!(history.unplaced.is_empty());
    let page = history.page().unwrap();
    assert_eq!(
        shown(&page),
        [
            "first", "1 cut", "second", "third", "1 large", "fourth", "1 cut", "fifth"
        ]
    );
    assert_eq!(page[2]["message"]["content"], "Second");
}

#[test]
fn a_cut_last_record_marks_a_gap_only_after_the_transcript_has_gone_quiet() {
    let id = "00000000-0000-4000-8000-000000000001";
    let before = claude_line("before", None, "user", "", "Question");
    let tail = cut(&claude_line(
        "last",
        Some("before"),
        "assistant",
        "",
        "Answer",
    ));
    for old in [false, true] {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(file, "{before}").unwrap();
        write!(file, "{tail}").unwrap();
        file.rewind().unwrap();
        let modified = if old {
            std::time::UNIX_EPOCH + Duration::from_secs(3600)
        } else {
            SystemTime::now()
        };
        file.set_modified(modified).unwrap();

        let history = History::index(file, id).unwrap();
        assert_eq!(lost(&history), (0, 0));
        let mut reader = Claude {
            session_id: Some(id.into()),
            history_only: true,
            history: Some(history),
            ..Claude::default()
        };
        let mut resident = HistoryHarness::default();
        resident.apply(reader.initialize().unwrap().events);
        assert_eq!(
            resident
                .items()
                .iter()
                .any(|item| item.id.starts_with("history-gap:")),
            old
        );
    }
}

#[test]
fn a_paused_transcript_writer_can_finish_the_last_record_in_an_open_reader() {
    for (old, finishes_during_open) in [(true, false), (true, true), (false, false)] {
        check_paused_writer(old, finishes_during_open);
    }
}

fn check_paused_writer(old: bool, finishes_during_open: bool) {
    let mut fixture = PausedTranscript::new(old);
    let mut reader = create_history_for_start(&fixture.launch).unwrap().1;
    if finishes_during_open {
        fixture.finish();
    }
    let mut resident = HistoryHarness::default();
    resident.apply_step(reader.initialize().unwrap());
    assert_eq!(
        resident
            .items()
            .iter()
            .any(|item| item.id.starts_with("history-gap:")),
        old
    );

    if !finishes_during_open {
        fixture.finish();
    }
    assert_tail_is_checked_again(reader.as_ref());
    resident.apply_step(reader.refresh_metadata().unwrap());

    let mut reopened = HistoryHarness::default();
    let mut fresh = create_history_for_start(&fixture.launch).unwrap().1;
    reopened.apply_step(fresh.initialize().unwrap());
    let items = resident.items();
    assert_eq!(items, reopened.items());
    assert_completed_tail(&items);
    assert!(reader.refresh_metadata().is_none());
}

/// An open reader looks at an incomplete record again by itself.
fn assert_tail_is_checked_again(reader: &dyn Adapter) {
    let wake = reader.metadata_wake().expect("a check is due");
    assert!(wake.at <= Instant::now() + TRANSCRIPT_WRITE_GRACE);
}

struct PausedTranscript {
    _directory: tempfile::TempDir,
    launch: Launch,
    path: PathBuf,
    writer: File,
    answer: String,
    split: usize,
}

impl PausedTranscript {
    fn new(old: bool) -> Self {
        Self::with_opening_blocks(old, 1)
    }

    fn with_opening_blocks(old: bool, count: usize) -> Self {
        let id = "00000000-0000-4000-8000-000000000001";
        let fixture = tempfile::tempdir().unwrap();
        let cwd = fixture.path().canonicalize().unwrap();
        let config = cwd.join("claude-config");
        let encoded: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = config.join("projects").join(encoded);
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{id}.jsonl"));
        let mut writer = File::options()
            .create_new(true)
            .append(true)
            .open(&transcript)
            .unwrap();
        let block = |uuid: &str, parent: &str, text: &str| {
            format!(
                r#"{{"parentUuid":{},"isSidechain":false,"timestamp":"2026-12-01T10:00:00Z","message":{{"id":"reply","role":"assistant","content":[{{"type":"text","text":{}}}]}},"type":"assistant","uuid":{},"sessionId":{}}}"#,
                json!(parent),
                json!(text),
                json!(uuid),
                json!(id)
            )
        };
        writeln!(
            writer,
            "{}",
            claude_line("before", None, "user", "", "Question")
        )
        .unwrap();
        let mut parent = "before".to_owned();
        for index in 0..count {
            let uuid = if index == 0 {
                "first-block".into()
            } else {
                format!("opening-{index}")
            };
            writeln!(writer, "{}", block(&uuid, &parent, "Opening block")).unwrap();
            parent = uuid;
        }
        let answer = block("last", &parent, "Answer in full");
        // The text block is complete JSON, but the outer record is still open.
        let prefix = &answer[..answer.find("}]").unwrap() + 1];
        write!(writer, "{prefix}").unwrap();
        // Keep this writer open on the same inode and age its incomplete write.
        if old {
            writer
                .set_modified(SystemTime::now() - Duration::from_secs(6))
                .unwrap();
        }
        let launch = Launch {
            provider: Provider::Claude,
            session_id: Some(id.into()),
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: cwd,
                environment: [("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into())].into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        let split = prefix.len();
        Self {
            _directory: fixture,
            launch,
            path: transcript,
            writer,
            answer,
            split,
        }
    }

    fn finish(&mut self) {
        writeln!(self.writer, "{}", &self.answer[self.split..]).unwrap();
    }

    fn indexed_reader(&self) -> Claude {
        let id = self.launch.session_id.as_ref().unwrap();
        Claude {
            session_id: Some(id.clone()),
            history: Some(History::index(File::open(&self.path).unwrap(), id).unwrap()),
            ready: true,
            ..Default::default()
        }
    }

    fn live_reader(&self) -> (Box<dyn Adapter>, HistoryHarness) {
        let mut reader = create_for_start(&self.launch).unwrap().1;
        let mut resident = HistoryHarness::default();
        let initial = reader.initialize().unwrap();
        let request = &initial.writes[0]["request_id"];
        let ready = reader
            .receive(json!({"type":"control_response",
                "session_id": self.launch.session_id,
                "response":{"subtype":"success","request_id":request,"response":{}}}))
            .unwrap();
        resident.apply_step(initial);
        resident.apply_step(ready);
        (reader, resident)
    }
}

fn assert_completed_tail(items: &[Item]) {
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].id, "reply:1");
    assert!(
        matches!(&items[2].content, ItemContent::Text { text, .. } if text == "Answer in full")
    );
}

#[test]
fn an_unfinished_tail_is_followed_after_another_file_takes_its_path() {
    let mut fixture = PausedTranscript::new(true);
    let mut reader = create_history_for_start(&fixture.launch).unwrap().1;
    let mut resident = HistoryHarness::default();
    resident.apply_step(reader.initialize().unwrap());
    let replacement = fixture.path.with_extension("replacement");
    let title = |name| {
        json!({
            "type":"custom-title", "sessionId":fixture.launch.session_id,
            "cwd":fixture.launch.recipe.working_directory,
            "customTitle":name
        })
    };
    let mut titles = File::create(&replacement).unwrap();
    writeln!(titles, "{}", title("Replacement")).unwrap();
    std::fs::rename(replacement, &fixture.path).unwrap();
    resident.apply_step(reader.refresh_metadata().unwrap());
    // The old file is still being written, and the title is read from the
    // file now at the path.
    assert_tail_is_checked_again(reader.as_ref());

    writeln!(titles, "{}", title("New title")).unwrap();
    let step = reader.refresh_metadata().unwrap();
    assert!(step.events.iter().any(|event| matches!(event,
        Event::Session { title: Some(title), .. } if title == "New title"
    )));
    assert!(step.history_append.is_none());
    assert_tail_is_checked_again(reader.as_ref());

    fixture.finish();
    assert_tail_is_checked_again(reader.as_ref());
    resident.apply_step(reader.refresh_metadata().unwrap());
    assert_completed_tail(&resident.items());
}

#[test]
fn a_completed_tail_from_disk_and_live_has_one_row_in_either_order() {
    for disk_first in [true, false] {
        let mut fixture = PausedTranscript::new(true);
        let (mut reader, mut resident) = fixture.live_reader();
        let live = serde_json::from_str(&fixture.answer).unwrap();
        fixture.finish();
        if disk_first {
            resident.apply_step(reader.refresh_metadata().unwrap());
            assert_completed_tail(&resident.items());
        }
        let completed = reader.receive(live).unwrap();
        assert!(!completed.events.contains(&Event::TurnStarted));
        assert!(!completed.events.contains(&Event::TurnStartConfirmed));
        resident.apply_step(completed);
        if !disk_first {
            resident.apply_step(reader.refresh_metadata().unwrap());
        }
        assert_completed_tail(&resident.items());
    }
}

#[test]
fn a_late_live_copy_of_the_saved_tail_keeps_its_block_ids_after_carrier_eviction() {
    let mut fixture = PausedTranscript::new(true);
    let mut reader = fixture.indexed_reader();
    let mut resident = HistoryHarness::default();
    resident.apply_step(reader.initialize().unwrap());
    fixture.finish();
    resident.apply_step(reader.refresh_metadata().unwrap());
    assert_completed_tail(&resident.items());

    evict_tail_carrier(&mut reader);
    resident.apply_step(
        reader
            .receive(serde_json::from_str(&fixture.answer).unwrap())
            .unwrap(),
    );
    assert_completed_tail(&resident.items());
}

#[test]
fn a_live_tail_uses_its_saved_block_base_after_paging_or_offset_eviction() {
    for cache_evicted in [false, true] {
        let mut fixture = PausedTranscript::with_opening_blocks(true, 101);
        let mut reader = fixture.indexed_reader();
        let mut resident = HistoryHarness::default();
        resident.apply_step(reader.initialize().unwrap());
        resident.apply_step(reader.command(Command::LoadEarlier).unwrap());
        if cache_evicted {
            reader.message_offsets.remove(&ScopedId::new(None, "reply"));
        }
        let before = resident.items();
        resident.apply_step(
            reader
                .receive(serde_json::from_str(&fixture.answer).unwrap())
                .unwrap(),
        );
        fixture.finish();
        resident.apply_step(reader.refresh_metadata().unwrap());
        let items = resident.items();
        assert_eq!(items.len(), before.len());
        assert_eq!(items[..102], before[..102]);
        assert_eq!(items[102].id, "reply:101");
        assert!(
            matches!(&items[102].content, ItemContent::Text { text, .. } if text == "Answer in full")
        );
    }
}

#[test]
fn a_saved_tail_keeps_its_position_when_its_opening_anchor_was_retracted() {
    for gap_already_shown in [false, true] {
        let mut fixture = PausedTranscript::new(gap_already_shown);
        let mut reader = fixture.indexed_reader();
        let mut resident = HistoryHarness::default();
        resident.apply_step(reader.initialize().unwrap());
        resident.apply_step(
            reader
                .receive(json!({
                    "type":"assistant", "uuid":"later", "supersedes":["first-block"],
                    "message":{"role":"assistant","content":[{"type":"text","text":"Later output"}]}
                }))
                .unwrap(),
        );
        fixture.finish();
        resident.apply_step(reader.refresh_metadata().unwrap());
        let items = resident.items();
        assert_eq!(
            items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["before:0", "reply:1", "later:0"],
            "gap was shown before recovery: {gap_already_shown}",
        );
    }
}

fn evict_tail_carrier(reader: &mut Claude) {
    assert!(reader.carrier_items.contains_key("last"));
    for carrier in 0..2048 {
        reader.track_carrier(&format!("later-{carrier}"), Vec::new(), None);
    }
    assert!(!reader.carrier_items.contains_key("last"));
    assert!(!reader.carrier_offsets.contains_key("last"));
}

#[derive(Debug)]
enum BusyTailDelivery {
    Disk,
    Live,
    Evicted,
}

#[test]
fn a_saved_tail_returns_to_its_position_after_the_busy_turn() {
    for delivery in [
        BusyTailDelivery::Disk,
        BusyTailDelivery::Live,
        BusyTailDelivery::Evicted,
    ] {
        let mut fixture = PausedTranscript::new(false);
        let mut reader = fixture.indexed_reader();
        let mut resident = HistoryHarness::default();
        resident.apply_step(reader.initialize().unwrap());
        assert!(reader.metadata_wake().is_some(), "{delivery:?}");
        let prompt = reader
            .command(Command::Prompt {
                text: "Next prompt".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            })
            .unwrap();
        let prompt_row = format!("{}:0", prompt.writes[0]["uuid"].as_str().unwrap());
        resident.apply_step(prompt);
        reader
            .history
            .as_mut()
            .unwrap()
            .tail
            .as_mut()
            .unwrap()
            .retry_at = Some(Instant::now());
        let live_first = !matches!(delivery, BusyTailDelivery::Disk);
        if live_first {
            resident.apply_step(
                reader
                    .receive(serde_json::from_str(&fixture.answer).unwrap())
                    .unwrap(),
            );
        }
        if matches!(delivery, BusyTailDelivery::Evicted) {
            evict_tail_carrier(&mut reader);
        }
        fixture.finish();
        assert!(reader.metadata_wake().is_none(), "{delivery:?}");
        assert!(reader.refresh_metadata().is_none(), "{delivery:?}");
        assert_eq!(
            resident.items().len(),
            3 + usize::from(live_first),
            "{delivery:?}"
        );

        let result = reader
            .receive(json!({"type":"result","subtype":"success"}))
            .unwrap();
        resident.apply_step(result);
        assert!(reader.metadata_wake().is_some(), "{delivery:?}");
        resident.apply_step(reader.refresh_metadata().unwrap());
        let items = resident.items();
        assert_eq!(items.len(), 4, "{delivery:?}");
        assert_completed_tail(&items[..3]);
        assert_eq!(items[3].id, prompt_row, "{delivery:?}");
    }
}

#[test]
fn a_completed_saved_tool_result_recovers_the_call_status_and_output() {
    for (status, output) in [
        (ToolStatus::Succeeded, "passed"),
        (
            ToolStatus::Stopped,
            "[Tool call interrupted by user] partial output",
        ),
    ] {
        for history_only in [true, false] {
            assert_saved_tool_result(status, output, history_only);
        }
    }
}

fn assert_saved_tool_result(status: ToolStatus, output: &str, history_only: bool) {
    let case = format!("{status:?} result, history only: {history_only}");
    let mut writer = tempfile::tempfile().unwrap();
    let call = claude_line("call", None, "assistant", "", "Run tests");
    let mut call: Value = serde_json::from_str(&call).unwrap();
    call["message"]["content"] = json!([{
        "type": "tool_use", "id": "test-call", "name": "Bash",
        "input": {"command": "cargo test"}
    }]);
    let id = call["sessionId"].as_str().unwrap();
    writeln!(writer, "{call}").unwrap();
    writeln!(
        writer,
        "{}",
        claude_line("between", Some("call"), "assistant", "", "While tests run")
    )
    .unwrap();
    write!(writer, r#"{{"parentUuid":"between","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"test-call","content":{},"#, json!(output)).unwrap();

    let open = |writer: &File| {
        let mut file = writer.try_clone().unwrap();
        file.rewind().unwrap();
        Claude {
            session_id: Some(id.into()),
            history: Some(History::index(file, id).unwrap()),
            history_only,
            ..Default::default()
        }
    };
    let mut reader = open(&writer);
    let mut resident = HistoryHarness::default();
    resident.apply_step(reader.initialize().unwrap());
    assert_eq!(resident.items().len(), 2, "{case}");
    assert_eq!(
        resident.items()[0].content.status(),
        Some(if history_only {
            ToolStatus::Running
        } else {
            ToolStatus::Stopped
        }),
        "{case}"
    );

    writer.seek(SeekFrom::End(0)).unwrap();
    writeln!(writer, r#""is_error":{}}},{{"type":"text","text":"Continue"}}]}},"type":"user","uuid":"result","sessionId":{}}}"#, status == ToolStatus::Stopped, json!(id)).unwrap();
    resident.apply_step(reader.refresh_metadata().unwrap());
    let mut reopened = HistoryHarness::default();
    reopened.apply_step(open(&writer).initialize().unwrap());
    let items = resident.items();
    assert_eq!(items, reopened.items(), "{case}");
    assert!(
        matches!(&items[0].content, ItemContent::Command {
        status: actual, output: actual_output, ..
    } if *actual == status && actual_output == output),
        "{case}"
    );
}

/// Each record's uuid, or what a gap in its place skipped.
fn shown(page: &[HistoryRecord]) -> Vec<String> {
    page.iter()
        .map(|record| match record.gap {
            Some(gap) => [(gap.damaged, "cut"), (gap.oversized, "large")]
                .into_iter()
                .filter(|(count, _)| *count > 0)
                .map(|(count, kind)| format!("{count} {kind}"))
                .collect::<Vec<_>>()
                .join(", "),
            None => record["uuid"].as_str().unwrap().to_owned(),
        })
        .collect()
}

/// How many messages `history` skipped as damaged and as too large, whether
/// or not a gap marks where they were.
fn lost(history: &History) -> (usize, usize) {
    history
        .chain
        .iter()
        .filter_map(|link| match link {
            Link::Gap(gap) => Some(gap),
            Link::Record(..) => None,
        })
        .chain([&history.unplaced])
        .fold((0, 0), |(damaged, oversized), gap| {
            (damaged + gap.damaged, oversized + gap.oversized)
        })
}

/// A transcript line in the field order Claude Code writes: parent and
/// branch first, then the message, and its type and UUID after it.
fn claude_line(uuid: &str, parent: Option<&str>, kind: &str, extra: &str, content: &str) -> String {
    let id = "00000000-0000-4000-8000-000000000001";
    format!(
        "{{\"parentUuid\":{},\"isSidechain\":false{extra},\"message\":{{\"role\":\"{kind}\",\"content\":{}}},\"type\":\"{kind}\",\"uuid\":\"{uuid}\",\"sessionId\":\"{id}\"}}",
        json!(parent),
        json!(content),
    )
}

fn index_lines(lines: &[String]) -> History {
    let mut file = tempfile::tempfile().unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
    file.rewind().unwrap();
    History::index(file, "00000000-0000-4000-8000-000000000001").unwrap()
}

/// The line cut short where its message's content begins.
fn cut(line: &str) -> String {
    line[..line.find("\"content\":").unwrap() + 14].to_owned()
}

#[test]
fn a_record_cut_short_still_names_its_parent_and_kind() {
    let line = claude_line("lost", Some("before"), "assistant", "", "Answer");
    let record = skipped_record(cut(&line).as_bytes(), 7, false);
    assert_eq!(record.at, 7);
    assert_eq!(record.parent, Some(Some("before".into())));
    // The type is written after the message; the role says it.
    assert_eq!(record.kind.as_deref(), Some("assistant"));
    assert_eq!(record.uuid, None);
    assert!(record.shown());
    let record = skipped_record(br#"{"parentUuid":null,"isSide"#, 0, false);
    assert_eq!(record.parent, Some(None));
    assert!(
        record.shown(),
        "what was cut is unknown, so it may have been seen"
    );
    let record = skipped_record(br#"{"parentU"#, 0, false);
    assert_eq!(record.parent, None);
    let side = claude_line("s", Some("p"), "user", "", "x")
        .replace("\"isSidechain\":false", "\"isSidechain\":true");
    assert!(!skipped_record(cut(&side).as_bytes(), 0, false).shown());
    let progress =
        br#"{"parentUuid":"a1","isSidechain":false,"type":"progress","data":{"output":"buil"#;
    assert!(!skipped_record(progress, 0, false).shown());
    let boundary = br#"{"parentUuid":null,"logicalParentUuid":"a1","isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation comp"#;
    let record = skipped_record(boundary, 0, false);
    assert!(record.compaction() && !record.shown());
}

/// Older Claude Code wrote a subagent's records into the main transcript.
/// The message a skipped record followed is found by its parent, never
/// in a subagent's records written between them.
#[test]
fn a_skipped_record_next_to_a_subagent_keeps_the_conversation_whole() {
    let side = |uuid: &str, parent: Option<&str>| {
        claude_line(uuid, parent, "assistant", "", "Subagent work")
            .replace("\"isSidechain\":false", "\"isSidechain\":true")
    };
    let lines = [
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        side("s1", None),
        side("s2", Some("s1")),
        claude_line(
            "huge",
            Some("a1"),
            "user",
            "",
            &"x".repeat(MAX_PAYLOAD + 10),
        ),
        claude_line("a2", Some("huge"), "assistant", "", "After"),
    ];
    let mut history = index_lines(&lines);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["u1", "a1", "1 large", "a2"]
    );
    // Cut before it named its parent, it followed the main conversation's
    // last message, not the subagent's.
    let mut lines = lines;
    lines[4] = r#"{"parentU"#.into();
    let mut history = index_lines(&lines);
    assert_eq!(shown(&history.page().unwrap()), ["u1", "a1", "1 cut", "a2"]);
}

/// After a rewind, both branches remain visible and the skipped prompt
/// stays at its recorded position before the new branch's answer.
#[test]
fn a_skipped_record_after_a_rewind_follows_its_own_parent() {
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        claude_line("u2", Some("a1"), "user", "", "Abandoned"),
        claude_line("a2", Some("u2"), "assistant", "", "Abandoned answer"),
        cut(&claude_line("u2b", Some("a1"), "user", "", "Instead")),
        claude_line("a3", Some("u2b"), "assistant", "", "New answer"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["u1", "a1", "u2", "a2", "1 cut", "a3"]
    );
    assert_eq!(lost(&history), (1, 0));
}

/// A crash cuts the record being written; on resume Claude Code goes on
/// from the last one it could read. The lost message is marked where it
/// was, including when a later branch names an unknown parent.
#[test]
fn a_message_lost_in_a_crash_is_marked_where_it_was() {
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        cut(&claude_line("u2", Some("a1"), "user", "", "Lost prompt")),
        claude_line("u2b", Some("a1"), "user", "", "Asked again"),
        claude_line("a2", Some("u2b"), "assistant", "", "Reply"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["u1", "a1", "1 cut", "u2b", "a2"]
    );
    assert!(history.unplaced.is_empty());
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        cut(&claude_line("u2", Some("a1"), "user", "", "Lost prompt")),
        claude_line("u2b", Some("a1"), "user", "", "Asked again"),
        claude_line("a2", Some("never-written"), "assistant", "", "Reply"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["u1", "a1", "1 cut", "u2b", "a2"]
    );
    assert_eq!(lost(&history), (1, 0));
}

#[test]
fn several_skipped_records_in_a_row_are_crossed_together() {
    let lines = [
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        cut(&claude_line("d1", Some("a1"), "user", "", "One")),
        cut(&claude_line("d2", Some("d1"), "assistant", "", "Two")),
        cut(&claude_line("d3", Some("d2"), "user", "", "Three")),
        claude_line("a2", Some("d3"), "assistant", "", "After"),
    ];
    let mut history = index_lines(&lines);
    assert_eq!(shown(&history.page().unwrap()), ["u1", "a1", "3 cut", "a2"]);
    // One cut before its parent still lands in the same place.
    let mut lines = lines;
    lines[3] = r#"{"parentUuid":"d"#.into();
    let mut history = index_lines(&lines);
    assert_eq!(shown(&history.page().unwrap()), ["u1", "a1", "3 cut", "a2"]);
    assert!(history.unplaced.is_empty());
}

#[test]
fn skipped_branch_ancestors_stay_on_each_side_of_interleaved_turns() {
    let mut history = index_lines(&[
        claude_line("root", None, "user", "", "Question"),
        cut(&claude_line("lost1", Some("root"), "assistant", "", "Lost")),
        claude_line("branch", Some("root"), "assistant", "", "Earlier branch"),
        cut(&claude_line("lost2", Some("lost1"), "user", "", "Lost too")),
        claude_line("reply", Some("lost2"), "assistant", "", "Reply"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["root", "1 cut", "branch", "1 cut", "reply"]
    );
    assert_eq!(lost(&history), (2, 0));
}

/// Cut progress, system or subagent records lose nothing the reader
/// would have seen, so nothing is reported missing.
#[test]
fn a_cut_record_that_was_never_shown_is_not_reported() {
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
        r#"{"parentUuid":"a1","isSidechain":false,"type":"progress","data":{"output":"buil"#.into(),
        claude_line("u2", Some("a1"), "user", "", "Next"),
    ]);
    assert_eq!(shown(&history.page().unwrap()), ["u1", "a1", "u2"]);
    assert_eq!(lost(&history), (0, 0));
    // Claude Code writes an attachment's body before its type, so a cut
    // attachment says what it was only by the field it was cut in. It is
    // not reported whether the next message names it or its parent.
    let attachment =
        r#"{"parentUuid":"a1","isSidechain":false,"attachment":{"type":"file","content":"abc"#;
    for parent in ["a1", "lost"] {
        let mut history = index_lines(&[
            claude_line("u1", None, "user", "", "Question"),
            claude_line("a1", Some("u1"), "assistant", "", "Answer"),
            attachment.into(),
            claude_line("u2", Some(parent), "user", "", "Next"),
        ]);
        assert_eq!(shown(&history.page().unwrap()), ["u1", "a1", "u2"]);
        assert_eq!(lost(&history), (0, 0));
    }
}

/// A marker takes no room on a page, so the record before it still
/// shares the page rather than waiting for the next one.
#[test]
fn a_marker_at_the_end_does_not_fill_a_page_alone() {
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line(
            "a1",
            Some("u1"),
            "assistant",
            "",
            &"x".repeat(HISTORY_PAGE as usize + 10),
        ),
        claude_line(
            "huge",
            Some("a1"),
            "user",
            "",
            &"x".repeat(MAX_PAYLOAD + 10),
        ),
    ]);
    assert_eq!(shown(&history.page().unwrap()), ["a1", "1 large"]);
    assert!(history.offset > 0, "the first prompt is on an earlier page");
    assert_eq!(shown(&history.page().unwrap()), ["u1"]);
}

/// A damaged compaction boundary still leads back to the turns it
/// summarised.
#[test]
fn a_damaged_compaction_boundary_keeps_the_turns_before_it() {
    let mut history = index_lines(&[
        claude_line("old", None, "user", "", "Old question"),
        claude_line("old-a", Some("old"), "assistant", "", "Old answer"),
        r#"{"parentUuid":null,"logicalParentUuid":"old-a","isSidechain":false,"type":"system","subtype":"compact_boundary","content":"Conversation comp"#.into(),
        claude_line("summary", Some("compact"), "user", ",\"isCompactSummary\":true", "Summary"),
        claude_line("a1", Some("summary"), "assistant", "", "Answer"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["old", "old-a", "summary", "a1"]
    );
    assert_eq!(lost(&history), (0, 0));
}

#[test]
fn oversized_tool_output_settles_only_the_call_on_its_saved_branch() {
    for (complete, parent) in [(false, "original"), (true, "original"), (true, "unknown")] {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(
            file,
            "{}",
            claude_line("prompt", None, "user", "", "Run the tests")
        )
        .unwrap();
        for (carrier, command) in [("original", "test settings"), ("sibling", "test profile")] {
            let mut call: Value =
                serde_json::from_str(&claude_line(carrier, Some("prompt"), "assistant", "", ""))
                    .unwrap();
            call["message"]["content"] = json!([{
                "type":"tool_use", "id":"same-call", "name":"Bash", "input":{"command":command}
            }]);
            writeln!(file, "{call}").unwrap();
        }
        if parent == "unknown" {
            writeln!(
                file,
                "{}",
                cut(&claude_line(
                    "unrelated",
                    Some("sibling"),
                    "user",
                    "",
                    "Earlier damaged record"
                ))
            )
            .unwrap();
        }
        let session = "00000000-0000-4000-8000-000000000001";
        let output = "x".repeat(MAX_PAYLOAD);
        let mut write_result = |parent: &str| {
            write!(file, r#"{{"parentUuid":"{parent}","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"same-call","content":"{output}"#).unwrap();
            if complete {
                writeln!(
                    file,
                    r#""}}]}},"type":"user","uuid":"oversized","sessionId":"{session}"}}"#
                )
                .unwrap();
            }
        };
        write_result(parent);
        if complete && parent == "original" {
            // A compaction can rewrite the same UUID with a new parent.
            write_result("sibling");
        }
        if complete {
            writeln!(
                file,
                "{}",
                claude_line(
                    "later",
                    Some("oversized"),
                    "assistant",
                    "",
                    "The run finished"
                )
            )
            .unwrap();
        }
        file.rewind().unwrap();
        let mut reader = Claude {
            session_id: Some(session.into()),
            history: Some(History::index(file, session).unwrap()),
            ..Default::default()
        };
        let mut resident = HistoryHarness::default();
        resident.apply_step(reader.initialize().unwrap());
        let items = resident.items();
        let status = |name| {
            items
                .iter()
                .find_map(|item| match &item.content {
                    ItemContent::Command {
                        command, status, ..
                    } if command == name => Some(*status),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(
            status("test settings"),
            if complete && parent == "original" {
                ToolStatus::Ended
            } else {
                ToolStatus::Stopped
            }
        );
        assert_eq!(status("test profile"), ToolStatus::Stopped);
        assert!(items.iter().any(|item| {
            item.id.starts_with("history-gap:")
                && matches!(&item.content, ItemContent::Delivery { body, .. } if body.contains("too large to show"))
        }));
        if complete {
            assert!(items.iter().any(|item| matches!(&item.content, ItemContent::Text { text, .. } if text == "The run finished")));
        }
    }
}

/// A record more than twice the read limit is skipped whole, and the
/// records after it are still read from where they start.
#[test]
fn a_record_longer_than_several_reads_is_skipped_whole() {
    let mut history = index_lines(&[
        claude_line("u1", None, "user", "", "Question"),
        claude_line(
            "huge",
            Some("u1"),
            "assistant",
            "",
            &"x".repeat(2 * MAX_PAYLOAD + 10),
        ),
        claude_line("u2", Some("huge"), "user", "", "Next"),
        claude_line("a2", Some("u2"), "assistant", "", "Reply"),
    ]);
    assert_eq!(
        shown(&history.page().unwrap()),
        ["u1", "1 large", "u2", "a2"]
    );
    assert_eq!(lost(&history), (0, 1));
}

#[test]
fn the_skipped_records_notice_reads_in_plain_words() {
    let skipped = |damaged, oversized| Gap {
        damaged,
        oversized,
        ..Gap::default()
    };
    assert_eq!(unplaced_records(skipped(0, 0), true, true), None);
    assert_eq!(
        unplaced_records(skipped(1, 0), true, true).unwrap(),
        "One saved message could not be read: it was cut short, for example when Claude Code was stopped while saving. Everything else in the conversation is shown, and Claude Code continues it as usual."
    );
    assert_eq!(
        unplaced_records(skipped(2, 3), true, false).unwrap(),
        "2 saved messages could not be read: they were cut short, for example when Claude Code was stopped while saving. 3 saved messages are too large to show, such as a very long tool output. Everything else in the conversation is shown."
    );
    let gap = |damaged, oversized| match gap_item(skipped(damaged, oversized), true).content {
        ItemContent::Delivery { summary, .. } => summary,
        _ => unreachable!(),
    };
    assert_eq!(gap(1, 0), "A message here could not be read");
    assert_eq!(gap(3, 0), "3 messages here could not be read");
    assert_eq!(gap(0, 1), "A message here is too large to show");
    assert_eq!(gap(1, 1), "2 messages here are not shown");
}

/// What `items` say about messages that could not be shown: whether in a gap
/// among the messages rather than a notice about them all, and the words.
fn losses_said(items: &[Item]) -> Vec<(bool, &str, &str)> {
    let mut said = items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Delivery { summary, body, .. } => Some((
                item.id.starts_with("history-gap:"),
                summary.as_str(),
                body.as_str(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    said.sort_unstable();
    said
}

/// A message with a known place is explained where it was, and nowhere else.
/// The notice above the conversation counts only those with no such place.
#[test]
fn a_skipped_message_is_explained_once() {
    const CUT: &str = "One saved message could not be read: it was cut short, for example when Claude Code was stopped while saving.";
    let start = [
        claude_line("u1", None, "user", "", "Question"),
        claude_line("a1", Some("u1"), "assistant", "", "Answer"),
    ];
    let unlocated = [
        r#"{"parentU"#.to_owned(),
        claude_line("u2", Some("a1"), "user", "", "Next question"),
    ];
    let located = [
        cut(&claude_line("a2", Some("u2"), "assistant", "", "Lost")),
        claude_line("u3", Some("a2"), "user", "", "After"),
    ];
    let transcript = |parts: &[&[String]]| parts.concat();
    let next = [claude_line("u2", Some("a1"), "user", "", "Next question")];
    let here = "A message here could not be read";
    let above = "Some saved messages are not shown";
    for resumes in [true, false] {
        let case = format!("Claude Code resumes it: {resumes}");
        let goes_on = if resumes {
            " Claude Code continues the conversation as usual."
        } else {
            ""
        };
        let opened = |lines: &[String]| {
            let mut reader = Claude {
                session_id: Some("00000000-0000-4000-8000-000000000001".into()),
                history_only: !resumes,
                history: Some(index_lines(lines)),
                ..Claude::default()
            };
            let mut resident = HistoryHarness::default();
            resident.apply_step(reader.initialize().unwrap());
            resident.items()
        };
        let explained = format!("{CUT}{goes_on}");

        let gap = opened(&transcript(&[&start, &next, &located]));
        assert_eq!(
            losses_said(&gap),
            [(true, here, explained.as_str())],
            "{case}"
        );
        assert_eq!(gap.len(), 5, "{case}");
        assert!(gap[3].id.starts_with("history-gap:"), "{case}");

        let both = opened(&transcript(&[&start, &unlocated, &located]));
        assert_eq!(
            losses_said(&both),
            [
                (false, above, explained.as_str()),
                (true, here, explained.as_str())
            ],
            "{case}"
        );

        let nowhere = opened(&transcript(&[&start, &unlocated]));
        let everything_else = format!(
            "{CUT} Everything else in the conversation is shown{}",
            if resumes {
                ", and Claude Code continues it as usual."
            } else {
                "."
            }
        );
        assert_eq!(
            losses_said(&nowhere),
            [(false, above, everything_else.as_str())],
            "{case}"
        );
    }
}

/// The provider keeps its own copy of a conversation, so one whose saved
/// transcript cagents cannot read still resumes, and the transcript says
/// so, rather than the card refusing to start at all. One with no
/// transcript has nothing to resume, and still refuses.
#[test]
fn an_unreadable_transcript_still_resumes_and_a_missing_one_refuses() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let config = root.path().join("config");
    let id = "00000000-0000-4000-8000-000000000001";
    let launch = |id: &str| Launch {
        provider: Provider::Claude,
        session_id: Some(id.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: cwd.clone(),
            environment: std::collections::BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                config.to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    // Nothing saved at all.
    assert!(matches!(
        create_for_start(&launch(id)),
        Err(SetupError::Unavailable(message))
            if message.starts_with(crate::chat::failure::MISSING_CLAUDE_TRANSCRIPT)
                && message.contains(config.join("projects").to_str().unwrap())
    ));
    // cagents may not read it, though Claude Code might.
    std::fs::create_dir_all(config.join("projects")).unwrap();
    let project = config.join("projects").join(
        cwd.to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>(),
    );
    std::fs::create_dir(&project).unwrap();
    let unreadable = project.join(format!("{id}.jsonl"));
    std::fs::write(&unreadable, "").unwrap();
    std::fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    let (spec, mut adapter) = create_for_start(&launch(id)).unwrap();
    assert!(!matches!(spec.transport, TransportSpec::History));
    let step = adapter.initialize_for_start().unwrap();
    let notice = step.events.iter().find_map(|event| match event {
        Event::Item(Item {
            content: ItemContent::Delivery { summary, body, .. },
            ..
        }) => Some((summary, body)),
        _ => None,
    });
    let (summary, body) = notice.expect("the transcript says what is missing");
    assert_eq!(
        summary,
        "Earlier messages in this conversation could not be shown"
    );
    assert!(body.starts_with("cagents could not read"), "{body}");
    assert!(body.contains("Details: "), "{body}");
    // Another conversation in the same project has no transcript.
    let missing = "00000000-0000-4000-8000-000000000002";
    assert!(matches!(
        create_for_start(&launch(missing)),
        Err(SetupError::Unavailable(message))
            if message.starts_with(crate::chat::failure::MISSING_CLAUDE_TRANSCRIPT)
                && message.contains(project.join(format!("{missing}.jsonl")).to_str().unwrap())
    ));
    // A reader with no provider has nothing to show and still refuses.
    std::fs::remove_dir(&cwd).unwrap();
    assert!(matches!(
        create_for_start(&launch(id)),
        Err(SetupError::Unavailable(message)) if message.starts_with("Cannot open")
    ));
}

/// The daemon starts a conversation that a helper serves and shows, so it
/// must not read a transcript of hundreds of megabytes a second time. It
/// still refuses one with no transcript, and starts what the helper would.
#[test]
fn a_conversation_another_process_serves_is_confirmed_but_not_read() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let config = root.path().join("config");
    let id = "00000000-0000-4000-8000-000000000001";
    let launch = Launch {
        provider: Provider::Claude,
        session_id: Some(id.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: cwd.clone(),
            environment: std::collections::BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                config.to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    assert!(matches!(
        create_unread(&launch, None),
        Err(SetupError::Unavailable(message))
            if message.starts_with(crate::chat::failure::MISSING_CLAUDE_TRANSCRIPT)
    ));
    let project = config.join("projects").join(
        cwd.to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>(),
    );
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        format!(
            "{}\n",
            json!({"type":"user","uuid":"prompt","parentUuid":null,"sessionId":id,"message":{"content":"Kept prompt"}})
        ),
    )
    .unwrap();
    let items = |adapter: &mut Box<dyn Adapter>| {
        adapter
            .initialize_for_start()
            .unwrap()
            .events
            .iter()
            .map(|event| match event {
                Event::History { items, .. } => items.len(),
                _ => 0,
            })
            .sum::<usize>()
    };
    let (read_spec, mut read) = create_for_start(&launch).unwrap();
    let (spec, mut unread) = create_unread(&launch, None).unwrap();
    assert_eq!(items(&mut read), 1);
    assert_eq!(items(&mut unread), 0);
    assert_eq!(spec.program, read_spec.program);
    assert_eq!(spec.arguments, read_spec.arguments);
    assert_eq!(spec.environment, read_spec.environment);
    let prepared = unread
        .provider_metadata()
        .prepared_claude_identity()
        .unwrap();
    assert!(prepared.validate(&launch).is_ok());

    // With its directory gone, no provider resumes it and this is what shows
    // it.
    std::fs::remove_dir(&cwd).unwrap();
    let (spec, mut reader) = create_unread(&launch, None).unwrap();
    assert!(matches!(spec.transport, TransportSpec::History));
    assert_eq!(items(&mut reader), 1);
}

#[test]
fn resumed_history_title_and_plan_share_the_relative_home() {
    let root = crate::test_fixture::tempdir().unwrap();
    let cwd = root.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let config = cwd.join("relative-home/.claude");
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let project = config.join("projects").join(project);
    std::fs::create_dir_all(&project).unwrap();
    let id = "00000000-0000-4000-8000-000000000001";
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({"type":"user","uuid":"saved-prompt","parentUuid":null,"sessionId":id,"cwd":cwd,"message":{"role":"user","content":"Saved prompt"}}),
            json!({"type":"custom-title","sessionId":id,"customTitle":"Saved title"})
        ),
    )
    .unwrap();
    let plans = config.join("plans");
    std::fs::create_dir(&plans).unwrap();
    let plan = plans.join("resume.md");
    std::fs::write(&plan, "# Saved plan").unwrap();

    let mut launch = Launch {
        provider: Provider::Claude,
        session_id: Some(id.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: cwd,
            environment: [("HOME".into(), "relative-home".into())].into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    for recorded in [None, Some("other-config")] {
        if let Some(recorded) = recorded {
            launch
                .recipe
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), recorded.into());
            launch
                .recipe
                .unset_environment
                .insert("CLAUDE_CONFIG_DIR".into());
        }
        let (_, mut adapter) = create_for_start(&launch).unwrap();
        let initial = adapter.initialize_for_start().unwrap();
        assert!(initial.events.iter().any(|event| matches!(event,
            Event::History { items, .. } if items.iter().any(|item| matches!(
                &item.content, ItemContent::Text { text, .. } if text == "Saved prompt"))
        )));
        let turn = adapter
            .receive(json!({"type":"result","subtype":"success","session_id":id}))
            .unwrap();
        assert!(turn.events.iter().any(|event| matches!(event,
            Event::Session { id: actual, title: Some(title) } if actual == id && title == "Saved title"
        )));
        let proposal = adapter
            .receive(plan_request("plan", json!({"planFilePath": plan})))
            .unwrap();
        assert_eq!(requested(&proposal).description, "# Saved plan");
    }
    launch.recipe.unset_environment.insert("HOME".into());
    assert!(matches!(
        create_for_start(&launch),
        Err(SetupError::Invalid(_))
    ));
}

#[test]
fn typed_start_and_read_only_history_keep_damaged_message_markers() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let config = root.path().join("config");
    let id = "00000000-0000-4000-8000-000000000001";
    let project = config.join("projects").join(
        cwd.to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>(),
    );
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        [
            claude_line("before", None, "user", "", "Before the damaged message"),
            cut(&claude_line(
                "lost",
                Some("before"),
                "assistant",
                "",
                "Interrupted answer",
            )),
            claude_line(
                "after",
                Some("lost"),
                "user",
                "",
                "After the damaged message",
            ),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let launch = Launch {
        provider: Provider::Claude,
        session_id: Some(id.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: cwd,
            environment: std::collections::BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                config.to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    for read_only in [false, true] {
        let (spec, mut adapter) = if read_only {
            create_history_for_start(&launch)
        } else {
            create_for_start(&launch)
        }
        .unwrap();
        assert_eq!(matches!(spec.transport, TransportSpec::History), read_only);
        let step = adapter.initialize_for_start().unwrap();
        let items = step
            .events
            .iter()
            .filter_map(|event| match event {
                Event::History { items, .. } => Some(items),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        for text in ["Before the damaged message", "After the damaged message"] {
            assert!(items.iter().any(
                |item| matches!(&item.content, ItemContent::Text { text: body, .. } if body == text)
            ));
        }
        assert!(items.iter().any(|item| item.id.starts_with("history-gap:") && matches!(&item.content, ItemContent::Delivery { summary, .. } if summary == "A message here could not be read")));
        if read_only {
            assert!(
                step.writes.is_empty(),
                "paging damaged history must not initialize a provider"
            );
        }
    }
}
