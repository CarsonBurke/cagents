//! Reads the conversation records in a Muse session's append-only log.
//!
//! Read the session stream, excluding the mirrored child streams and model
//! input records. Muse documents the envelope and the durable run events in
//! its audit and deterministic replay cookbooks. The dated tree contains
//! session logs from before the provider added a retained-frame wrapper too.

use crate::{
    chat::{Item, ItemContent, Phase, Role, ToolStatus},
    fs_safety::{Root, first_entries_beneath, open_beneath, open_directory_beneath},
};
use serde_json::Value;
use std::{collections::HashMap, ffi::OsString, fs::File, path::Path};

const MAX_DATE_ENTRIES: usize = 50_000;
const MAX_TOOL_RESULTS: usize = 4_096;
const MAX_TOOL_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn open(root: &Root, id: &str) -> Result<File, String> {
    let parsed = uuid::Uuid::parse_str(id).map_err(|_| "Muse's conversation ID is invalid")?;
    if !parsed.hyphenated().to_string().eq_ignore_ascii_case(id) {
        return Err("Muse's conversation ID is invalid".into());
    }
    let sessions =
        open_directory_beneath(root, Path::new("sessions")).map_err(|error| error.to_string())?;
    let file = Path::new(id).join("session.jsonl");
    let mut remaining = MAX_DATE_ENTRIES;
    let mut found = None;
    for year in date_entries(&sessions, Path::new(""), 4, 1..=9_999, &mut remaining)? {
        for month in date_entries(&sessions, Path::new(&year), 2, 1..=12, &mut remaining)? {
            let month = Path::new(&year).join(month);
            for day in date_entries(&sessions, &month, 2, 1..=31, &mut remaining)? {
                let date = month.join(day);
                match open_beneath(&sessions, &date.join(&file)) {
                    Ok(log) if log.metadata().is_ok_and(|metadata| metadata.is_file()) => {
                        if found.replace(log).is_some() {
                            return Err("Muse saved more than one log for this conversation".into());
                        }
                    }
                    Err(error) if error.is_not_found() => {}
                    // A symlink or a file can look like a date when listing
                    // the month. It cannot contain a candidate conversation.
                    Err(_) if open_directory_beneath(&sessions, &date).is_err() => {}
                    Err(error) => return Err(error.to_string()),
                    Ok(_) => return Err("Muse's conversation log is not a regular file".into()),
                }
            }
        }
    }
    found.ok_or_else(|| "Muse's saved conversation log is missing".into())
}

fn date_entries(
    root: &Root,
    path: &Path,
    digits: usize,
    range: std::ops::RangeInclusive<u16>,
    remaining: &mut usize,
) -> Result<Vec<OsString>, String> {
    let (entries, more) = match first_entries_beneath(root, path, *remaining) {
        Ok(entries) => entries,
        // A date-shaped entry that isn't a searchable directory is not a
        // source of history. Its children cannot be resolved through it.
        Err(_) if !path.as_os_str().is_empty() => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    if more {
        return Err("Muse's saved conversation tree is too large to search".into());
    }
    *remaining -= entries.len();
    Ok(entries
        .into_iter()
        .filter(|entry| {
            entry.to_str().is_some_and(|name| {
                name.len() == digits
                    && name.bytes().all(|byte| byte.is_ascii_digit())
                    && name
                        .parse::<u16>()
                        .is_ok_and(|value| range.contains(&value))
            })
        })
        .collect())
}

/// Reads newest to oldest. A result precedes the corresponding call during
/// the read, so it can enrich that call without adding a second row.
pub(super) struct Decoder {
    session: String,
    results: HashMap<String, ToolResult>,
    output_bytes: usize,
}

struct ToolResult {
    status: ToolStatus,
    output: String,
    at: Option<u64>,
}

impl Decoder {
    pub(super) fn new(id: &str) -> Self {
        Self {
            session: id.into(),
            results: HashMap::new(),
            output_bytes: 0,
        }
    }

    /// Items within a physical line are returned oldest first.
    pub(super) fn items(&mut self, line: &[u8], offset: u64) -> Vec<Item> {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        if record["retained_frame"].is_string() {
            if let Some(children) = record["children"].as_array() {
                for (index, child) in children.iter().enumerate().rev() {
                    if let Some(record) = child["record_json"]
                        .as_str()
                        .and_then(|raw| serde_json::from_str(raw).ok())
                    {
                        let first = items.len();
                        self.record(&record, offset, index, &mut items);
                        items[first..].reverse();
                    }
                }
                items.reverse();
            }
        } else {
            self.record(&record, offset, 0, &mut items);
        }
        items
    }

    fn record(&mut self, record: &Value, offset: u64, child: usize, items: &mut Vec<Item>) {
        if record["schema_version"].as_u64() != Some(1)
            || record["record_type"] != "event"
            || record["durability"] != "durable"
            || record["stream"]["kind"] != "session"
            || !record["stream"]["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&self.session))
            || record["payload_type"] != "runtime.session"
            || record["payload_schema_version"].as_u64() != Some(1)
            || record["payload"]["kind"] != "run"
        {
            return;
        }
        let payload = &record["payload"];
        let event = &payload["event"];
        let Some(run) = identifier(&payload["run_id"]) else {
            return;
        };
        let at = record["recorded_at"].as_u64().map(|micros| micros / 1_000);
        match event["kind"].as_str() {
            Some("started" | "user_prompt_display") => {
                if let Some(prompt) = event["prompt"].as_str().filter(|text| !text.is_empty()) {
                    items.push(text_item(
                        format!("muse:user:{run}"),
                        Role::User,
                        prompt,
                        Phase::Final,
                        at,
                    ));
                }
            }
            Some("assistant_message_committed") => {
                if let Some(text) = event["text"].as_str().filter(|text| !text.is_empty()) {
                    let id = identifier(&event["message_id"])
                        .map(|message| format!("muse:assistant:{message}"))
                        .or_else(|| {
                            record["sequence"]
                                .as_u64()
                                .map(|sequence| format!("muse:sequence:{sequence}"))
                        })
                        .unwrap_or_else(|| format!("muse:offset:{offset}:{child}"));
                    let phase = if event["phase"] == "commentary" {
                        Phase::Commentary
                    } else {
                        Phase::Final
                    };
                    items.push(text_item(id, Role::Assistant, text, phase, at));
                }
            }
            Some("assistant_tool_calls_committed") => {
                for call in event["tool_calls"].as_array().into_iter().flatten() {
                    if let Some(item) = self.tool(run, call, at) {
                        items.push(item);
                    }
                }
            }
            Some("tool_result_batch_committed") => {
                self.remember_results(run, event, at);
            }
            _ => {}
        }
    }

    fn tool(&mut self, run: &str, call: &Value, at: Option<u64>) -> Option<Item> {
        let id = tool_id(run, &call["call_id"])?;
        let name = identifier(&call["name"])?;
        let input = match &call["args"] {
            Value::String(args) => args.clone(),
            Value::Null => String::new(),
            args => args.to_string(),
        };
        let (status, output, finished) = match self.results.remove(&id) {
            Some(mut result) => {
                self.output_bytes -= result.output.len();
                if name == "bash" {
                    result.read_shell_outcome();
                }
                (result.status, result.output, result.at.or(at))
            }
            None => (ToolStatus::Ended, String::new(), at),
        };
        Some(Item {
            started_at: at,
            id,
            role: Role::Assistant,
            content: ItemContent::Tool {
                name: name.into(),
                input,
                output,
                status,
            },
            at: finished,
        })
    }

    fn remember_results(&mut self, run: &str, event: &Value, at: Option<u64>) {
        for row in event["results"].as_array().into_iter().flatten().rev() {
            if self.results.len() == MAX_TOOL_RESULTS {
                break;
            }
            let (Some(id), Some(text)) = (tool_id(run, &row["tool_call_id"]), row["text"].as_str())
            else {
                continue;
            };
            let std::collections::hash_map::Entry::Vacant(entry) = self.results.entry(id) else {
                continue;
            };
            let status = if text.starts_with("tool failed: ") {
                ToolStatus::Failed
            } else {
                ToolStatus::Succeeded
            };
            let output = if text.len() <= MAX_TOOL_OUTPUT_BYTES - self.output_bytes {
                text.into()
            } else {
                String::new()
            };
            self.output_bytes += output.len();
            entry.insert(ToolResult { status, output, at });
        }
    }
}

fn identifier(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
}

fn tool_id(run: &str, call: &Value) -> Option<String> {
    identifier(call).map(|call| format!("muse:tool:{}:{run}:{call}", run.len()))
}

impl ToolResult {
    /// Bash reports the command's outcome inside the result text. Files read
    /// by another tool may happen to contain that shape too.
    fn read_shell_outcome(&mut self) {
        if let Ok(shell) = serde_json::from_str::<Value>(&self.output)
            && shell["command"].is_string()
            && let (Some(code), Some(output)) =
                (shell["exit_code"].as_i64(), shell["output"].as_str())
        {
            if code != 0 {
                self.status = ToolStatus::Failed;
            }
            self.output = output.into();
        }
    }
}

fn text_item(id: String, role: Role, text: &str, phase: Phase, at: Option<u64>) -> Item {
    Item {
        started_at: at,
        id,
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase,
        },
        at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, io::Read, os::unix::fs::symlink};

    const SESSION: &str = "01a1f155-1f9e-7081-b35f-88ead0a9187d";
    const CHILD: &str = "01a1f155-1f9e-7081-b35f-88ead0a9187e";
    const RUN: &str = "8d2413ad-1d96-44ee-95a6-b6ae4924fa0d";

    fn record(session: &str, sequence: u64, event: Value) -> Value {
        json!({
            "schema_version": 1,
            "stream": {"kind": "session", "id": session},
            "record_type": "event",
            "durability": "durable",
            "sequence": sequence,
            "recorded_at": 1_789_000_000_000_000 + sequence * 1000,
            "payload_type": "runtime.session",
            "payload_schema_version": 1,
            "payload": {"kind": "run", "run_id": RUN, "event": event},
        })
    }

    fn decode(decoder: &mut Decoder, sequence: u64, event: Value) -> Vec<Item> {
        decoder.items(
            &serde_json::to_vec(&record(SESSION, sequence, event)).unwrap(),
            sequence,
        )
    }

    fn item(decoder: &mut Decoder, sequence: u64, event: Value) -> Item {
        let [item]: [Item; 1] = decode(decoder, sequence, event).try_into().unwrap();
        item
    }

    fn log_path(root: &Path, year: &str, session: &str) -> std::path::PathBuf {
        root.join("sessions")
            .join(year)
            .join("12/02")
            .join(session)
            .join("session.jsonl")
    }

    #[test]
    fn finds_only_an_exact_saved_session_in_its_date_tree() {
        let directory = tempfile::tempdir().unwrap();
        let root = Root::open(directory.path()).unwrap();
        let earlier = log_path(directory.path(), "2025", SESSION);
        let other = log_path(directory.path(), "2026", CHILD);
        let outside_dates = log_path(directory.path(), "archive", SESSION);
        for (path, text) in [
            (&earlier, "wanted"),
            (&other, "other"),
            (&outside_dates, "archive"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut contents = String::new();
        open(&root, SESSION)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "wanted");
        assert!(open(&root, &SESSION[..8]).is_err());
        assert!(open(&root, "../other/session.jsonl").is_err());

        let duplicate = log_path(directory.path(), "2026", SESSION);
        fs::create_dir_all(duplicate.parent().unwrap()).unwrap();
        fs::write(duplicate, "duplicate").unwrap();
        assert!(open(&root, SESSION).unwrap_err().contains("more than one"));
    }

    #[test]
    fn a_session_or_log_symlink_is_not_a_transcript_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = Root::open(directory.path()).unwrap();
        let log = log_path(directory.path(), "2026", SESSION);
        let session = log.parent().unwrap();
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        let unrelated = directory.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let other_log = unrelated.join("session.jsonl");
        fs::write(&other_log, "not the requested conversation").unwrap();

        symlink(&unrelated, session).unwrap();
        assert!(open(&root, SESSION).is_err());
        fs::remove_file(session).unwrap();
        fs::create_dir(session).unwrap();
        symlink(other_log, log).unwrap();
        assert!(open(&root, SESSION).is_err());
    }

    #[test]
    fn uses_the_display_prompt_and_ignores_internal_or_foreign_records() {
        let mut decoder = Decoder::new(SESSION);
        let display = item(
            &mut decoder,
            12,
            json!({
                "kind": "user_prompt_display",
                "prompt": "Inspect [Image 1].",
            }),
        );
        let started = item(
            &mut decoder,
            11,
            json!({
                "kind": "started",
                "prompt": "Inspect the attached image.",
            }),
        );
        let answer = item(
            &mut decoder,
            13,
            json!({
                "kind": "assistant_message_committed",
                "message_id": "answer",
                "text": "Reading the attachment.",
                "phase": "commentary",
            }),
        );
        assert_eq!(display.id, started.id);
        assert!(
            matches!(display.content, ItemContent::Text { text, .. } if text == "Inspect [Image 1].")
        );
        assert_eq!(answer.at, Some(1_789_000_000_013));
        assert!(matches!(
            answer.content,
            ItemContent::Text {
                phase: Phase::Commentary,
                ..
            }
        ));

        let mirrored = record(
            CHILD,
            14,
            json!({"kind": "started", "prompt": "child task"}),
        );
        assert!(
            decoder
                .items(&serde_json::to_vec(&mirrored).unwrap(), 14)
                .is_empty()
        );
        assert!(
            decode(
                &mut decoder,
                15,
                json!({
                    "kind": "model_request_configured",
                    "base_instructions": "internal",
                })
            )
            .is_empty()
        );
        assert!(decoder.items(br#"{"payload":"unfinished"#, 16).is_empty());
    }

    #[test]
    fn retained_records_keep_order_and_attach_the_newest_outcome_to_each_call() {
        let call = record(
            SESSION,
            10,
            json!({
                "kind": "assistant_tool_calls_committed",
                "tool_calls": [
                    {"call_id": "first", "name": "read_file", "args": "{\"path\":\"notes.md\"}"},
                    {"call_id": "second", "name": "bash", "args": {"command": "pwd"}},
                    {"call_id": "third", "name": "read_file", "args": {}},
                ],
            }),
        );
        let result = record(
            SESSION,
            11,
            json!({
                "kind": "tool_result_batch_committed",
                "results": [
                    {"tool_call_id": "first", "tool_call_index": 0, "text": "earlier"},
                    {"tool_call_id": "second", "tool_call_index": 1,
                 "text": "{\"command\":\"pwd\",\"exit_code\":1,\"terminal_status\":\"completed\",\"output\":\"failed to read directory\"}"},
                ],
            }),
        );
        let answer = record(
            SESSION,
            12,
            json!({
                "kind": "assistant_message_committed",
                "message_id": "answer",
                "text": "Done.",
                "phase": "final_answer",
            }),
        );
        let frame = json!({
            "retained_frame": "session_permission_transaction",
            "children": [
                {"record_json": call.to_string()},
                {"record_json": result.to_string()},
                {"record_json": answer.to_string()},
            ],
        });
        let mut decoder = Decoder::new(SESSION);
        assert!(
            decode(
                &mut decoder,
                13,
                json!({
                    "kind": "tool_result_batch_committed",
                    "results": [{"tool_call_id": "first", "text": "tool failed: file missing"}],
                })
            )
            .is_empty()
        );
        let items = decoder.items(&serde_json::to_vec(&frame).unwrap(), 100);
        assert!(matches!(&items[..], [first, second, third, answer]
            if matches!(&first.content, ItemContent::Tool { input, output, status: ToolStatus::Failed, .. }
                if input == r#"{"path":"notes.md"}"# && output == "tool failed: file missing")
            && matches!(&second.content, ItemContent::Tool { output, status: ToolStatus::Failed, .. }
                if output == "failed to read directory")
            && matches!(&third.content, ItemContent::Tool { status: ToolStatus::Ended, .. })
            && matches!(&answer.content, ItemContent::Text { text, phase: Phase::Final, .. } if text == "Done.")
        ));
        assert!(decoder.results.is_empty());
        assert_eq!(decoder.output_bytes, 0);
    }
}
