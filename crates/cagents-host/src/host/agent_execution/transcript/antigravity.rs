//! Antigravity's saved trajectory log, read without loading a conversation.

use crate::{
    chat::{Item, ItemContent, Phase, Role, ToolStatus},
    fs_safety::{Root, open_beneath},
};
use serde::Deserialize;
use serde_json::Value;
use std::{fs::File, path::Path};

pub(super) fn open(root: &Root, id: &str) -> Result<File, String> {
    uuid::Uuid::try_parse(id).map_err(|_| "Invalid Antigravity conversation ID")?;
    let logs = Path::new("brain").join(id).join(".system_generated/logs");
    // The compact log may already have clipped the messages. Prefer the
    // provider's full copy when it exists so `--full` can show the text.
    let file = match open_beneath(root, &logs.join("transcript_full.jsonl")) {
        Err(error) if error.is_not_found() => open_beneath(root, &logs.join("transcript.jsonl")),
        result => result,
    }
    .map_err(|error| {
        if error.is_not_found() {
            "Antigravity has no saved transcript for this conversation"
        } else {
            "Cannot open the saved Antigravity transcript"
        }
    })?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("The saved Antigravity transcript is not a regular file".into());
    }
    Ok(file)
}

#[derive(Deserialize)]
struct Step<'a> {
    step_index: u64,
    source: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    status: &'a str,
    created_at: Option<&'a str>,
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<Call>,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default)]
    args: Value,
}

pub(super) fn items(line: &[u8], _offset: u64) -> Vec<Item> {
    let Ok(step) = serde_json::from_slice::<Step<'_>>(line) else {
        return Vec::new();
    };
    let role = match (step.source, step.kind, step.status) {
        ("USER_EXPLICIT", "USER_INPUT", "DONE") => Role::User,
        ("MODEL", "PLANNER_RESPONSE", "DONE") => Role::Assistant,
        _ => return Vec::new(),
    };
    let at = step
        .created_at
        .and_then(crate::account::parse_rfc3339)
        .and_then(|seconds| seconds.checked_mul(1_000))
        .and_then(|millis| u64::try_from(millis).ok());
    let item = |part, content| Item {
        id: format!("agy/{}/{part}", step.step_index),
        role,
        started_at: at,
        at,
        content,
    };
    let mut items = Vec::new();
    let text = step.content.as_deref().and_then(|text| match role {
        Role::User => user_text(text),
        _ => Some(text),
    });
    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
        let phase = if role == Role::Assistant && !step.tool_calls.is_empty() {
            Phase::Commentary
        } else {
            Phase::Final
        };
        items.push(item(
            "message".to_owned(),
            ItemContent::Text {
                text: text.to_owned(),
                thinking: false,
                phase,
            },
        ));
    }
    if role == Role::Assistant {
        for (index, call) in step.tool_calls.into_iter().enumerate() {
            if call.name.trim().is_empty() {
                continue;
            }
            let summary = call.summary();
            items.push(item(
                format!("tool/{index}"),
                ItemContent::Tool {
                    name: call.name,
                    input: summary,
                    output: String::new(),
                    // The completed planner step records the requested call.
                    // It does not say whether that call finished or succeeded.
                    status: ToolStatus::Ended,
                },
            ));
        }
    }
    items
}

fn user_text(text: &str) -> Option<&str> {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let text = text.trim();
    let Some(wrapped) = text.strip_prefix(OPEN) else {
        return Some(text);
    };
    // Match the closing wrapper next to the provider's metadata or the end
    // of the record, allowing the user's text to quote the tag itself.
    wrapped.match_indices(CLOSE).find_map(|(index, _)| {
        let after = wrapped[index + CLOSE.len()..].trim_start();
        (after.is_empty()
            || after.starts_with("<ADDITIONAL_METADATA>")
            || after.starts_with("<USER_SETTINGS_CHANGE>"))
        .then(|| wrapped[..index].trim())
    })
}

impl Call {
    fn summary(&self) -> String {
        ["CommandLine", "TargetFile", "Description"]
            .into_iter()
            .find_map(|key| self.args.get(key)?.as_str().filter(|text| !text.is_empty()))
            .map_or_else(String::new, |text| {
                // The compact log JSON-encodes argument values in strings.
                serde_json::from_str::<String>(text).unwrap_or_else(|_| text.to_owned())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read, os::unix::fs::symlink};

    #[test]
    fn reads_only_regular_logs_for_the_named_conversation() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = Root::open(directory.path()).unwrap();
        let id = "10ccc3e9-2641-4c92-8b48-ba45a68a0f83";
        let logs = directory
            .path()
            .join("brain")
            .join(id)
            .join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("transcript.jsonl"), "compact").unwrap();
        let read = || {
            let mut content = String::new();
            open(&root, id)?.read_to_string(&mut content).unwrap();
            Ok::<_, String>(content)
        };
        assert_eq!(read().unwrap(), "compact");
        fs::write(logs.join("transcript_full.jsonl"), "full").unwrap();
        assert_eq!(read().unwrap(), "full");
        fs::remove_file(logs.join("transcript_full.jsonl")).unwrap();
        symlink("transcript.jsonl", logs.join("transcript_full.jsonl")).unwrap();
        assert!(read().is_err());
        assert!(open(&root, "../another").is_err());
    }

    #[test]
    fn projects_only_user_and_model_steps_and_keeps_ids_across_file_rewrites() {
        let line = br#"{"step_index":7,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nQuote </USER_REQUEST> here.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>private</ADDITIONAL_METADATA>"}"#;
        let user = items(line, 123);
        assert_eq!(user, items(line, 456));
        assert_eq!(user[0].role, Role::User);
        assert!(
            matches!(&user[0].content, ItemContent::Text { text, .. } if text == "Quote </USER_REQUEST> here.")
        );
        assert!(items(br#"{"step_index":8,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"private"}"#, 0).is_empty());
        assert!(items(br#"{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","content":"partial"}"#, 0).is_empty());
        assert!(items(br#"{"step_index":10,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>broken wrapper"}"#, 0).is_empty());
    }

    #[test]
    fn shows_the_completed_planner_message_and_requested_tools_in_order() {
        let steps = items(br#"{"step_index":10,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"I will run the tests.","thinking":"private","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"make test\"","Cwd":"private"}},{"name":"write_to_file","args":{"TargetFile":"notes.txt","CodeContent":"private"}}]}"#, 0);
        assert_eq!(steps.len(), 3);
        assert!(
            matches!(&steps[0].content, ItemContent::Text { text, phase: Phase::Commentary, thinking: false } if text == "I will run the tests.")
        );
        assert!(
            matches!(&steps[1].content, ItemContent::Tool { name, input, status: ToolStatus::Ended, output } if name == "run_command" && input == "make test" && output.is_empty())
        );
        assert!(
            matches!(&steps[2].content, ItemContent::Tool { name, input, .. } if name == "write_to_file" && input == "notes.txt")
        );
    }
}
