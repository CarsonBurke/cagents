//! What the steps Antigravity saves show, told as `session/load` tells it.
//!
//! `agy` replays a conversation from the same steps, as session updates. Those
//! are made here as it makes them, so that its own parser shows a conversation
//! alike whether an agent told it or its database was read. The fields and the
//! rules were found with Antigravity 1.6.6, from conversations made up for it;
//! `tests/saved_steps.json` has them beside what it replayed of them.
use super::super::protobuf::{field, fields, number};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

// `CortexStepType`. The others show nothing: a checkpoint, or something the
// harness told the model.
pub(super) const USER_INPUT: i64 = 14;
pub(super) const PLANNER_RESPONSE: i64 = 15;
pub(super) const ERROR_MESSAGE: i64 = 17;
pub(super) const GENERIC: i64 = 132;
// `CortexStepStatus`.
const DONE: u64 = 3;
/// A compaction let go of the step. `session/load` leaves its call out, but it
/// is still saved, and was said.
const CLEARED: u64 = 5;
const ERROR: u64 = 7;

pub(super) struct SavedStep {
    pub index: i64,
    pub kind: i64,
    pub payload: Vec<u8>,
}

/// The message inside of `message` that the `path` of fields leads to.
fn inside<'a>(message: &'a [u8], path: &[u64]) -> Option<&'a [u8]> {
    path.iter()
        .try_fold(message, |message, number| field(message, *number))
}

fn text(message: &[u8], path: &[u64]) -> Option<String> {
    inside(message, path)
        .filter(|text| !text.is_empty())
        .map(|text| String::from_utf8_lossy(text).into_owned())
}

fn chunk(kind: &str, content: Value) -> Value {
    json!({"sessionUpdate": kind, "content": content})
}

impl SavedStep {
    fn status(&self) -> u64 {
        number(&self.payload, 4).unwrap_or(0)
    }

    /// The updates that tell of this step in a conversation that works in
    /// `folder`. `spoken` is whether the agent has written anything since the
    /// person last did, which its next message then stands apart from.
    pub fn updates(&self, folder: &Path, spoken: &mut bool) -> Vec<Value> {
        match self.kind {
            USER_INPUT => {
                let said = self.asked();
                if !said.is_empty() {
                    *spoken = false;
                }
                said
            }
            PLANNER_RESPONSE => self.answered(spoken),
            ERROR_MESSAGE => self.failure().into_iter().collect(),
            GENERIC => self.call(folder).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Whether the agent writes anything here.
    pub fn speaks(&self) -> bool {
        self.kind == PLANNER_RESPONSE && {
            let mut spoken = false;
            self.answered(&mut spoken);
            spoken
        }
    }

    fn asked(&self) -> Vec<Value> {
        let Some(input) = field(&self.payload, 19) else {
            return Vec::new();
        };
        let mut parts = Vec::new();
        let read = fields(input, 3, |part| {
            if let Some(said) = text(part, &[1]) {
                parts.push(json!({"type": "text", "text": said}));
            } else if let Some(uri) = text(part, &[2, 1, 5]) {
                let name = uri.rsplit('/').next().unwrap_or_default();
                parts.push(json!({"type": "resource_link", "name": name, "uri": uri}));
            }
            Some(())
        });
        if read.is_none() || parts.is_empty() {
            parts = text(input, &[2])
                .map(|said| json!({"type": "text", "text": said}))
                .into_iter()
                .collect();
        }
        parts
            .into_iter()
            .map(|part| chunk("user_message_chunk", part))
            .collect()
    }

    /// The pictures the person sent along, as `agy` keeps them in `home`.
    /// `session/load` leaves them out.
    pub fn pictures(&self, home: &Path) -> Vec<String> {
        let mut pictures = Vec::new();
        if self.kind == USER_INPUT
            && let Some(input) = field(&self.payload, 19)
        {
            fields(input, 9, |media| {
                if let Some(path) = text(media, &[5])
                    && text(media, &[1]).is_some_and(|mime| mime.starts_with("image/"))
                    && Path::new(&path).starts_with(home)
                    && !Path::new(&path)
                        .components()
                        .any(|part| part == Component::ParentDir)
                {
                    pictures.push(path);
                }
                Some(())
            });
        }
        pictures
    }

    fn message(&self, kind: &str, said: String) -> Value {
        let mut chunk = chunk(kind, json!({"type": "text", "text": said}));
        chunk["messageId"] = format!("step-{}", self.index).into();
        chunk
    }

    fn answered(&self, spoken: &mut bool) -> Vec<Value> {
        if self.status() == ERROR {
            return Vec::new();
        }
        let mut updates = Vec::new();
        if let Some(thought) = text(&self.payload, &[20, 3]) {
            updates.push(self.message("agent_thought_chunk", thought));
        }
        if let Some(said) = text(&self.payload, &[20, 1]) {
            let apart = if std::mem::replace(spoken, true) {
                "\n\n"
            } else {
                ""
            };
            updates.push(self.message("agent_message_chunk", format!("{apart}{said}")));
        }
        updates
    }

    fn failure(&self) -> Option<Value> {
        let failure = field(&self.payload, 24)?;
        if number(failure, 5) != Some(1) {
            return None;
        }
        let error = field(failure, 3)?;
        let short = || text(error, &[1]);
        let said = text(error, &[9])
            .or_else(|| (number(error, 4) == Some(1)).then(short).flatten())
            .or_else(|| text(error, &[2]))
            .or_else(short)?;
        Some(self.message("agent_message_chunk", format!("\n⚠ {said}\n")))
    }

    fn call(&self, folder: &Path) -> Option<Value> {
        let call = inside(&self.payload, &[5, 4])?;
        let id = text(call, &[1])?;
        let name = text(call, &[2]).unwrap_or_default();
        let input: Value = field(call, 3)
            .and_then(|input| serde_json::from_slice(input).ok())
            .unwrap_or_default();
        let status = match self.status() {
            DONE => "completed",
            CLEARED if field(&self.payload, 31).is_none() => "completed",
            _ => "failed",
        };
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "name": name,
            "status": status,
            "args": input.clone(),
        });
        let named = |field: &str| input[field].as_str().filter(|value| !value.is_empty());
        let (kind, title) = match name.as_str() {
            "run_command" => ("execute", named("CommandLine").map(str::to_owned)),
            "read_file" | "edit_file" | "write_file" => (
                if name == "read_file" { "read" } else { "edit" },
                named("Path").map(|path| {
                    update["locations"] = json!([{ "path": path }]);
                    format!("File {}", from(folder, Path::new(path)).display())
                }),
            ),
            "search_web" => (
                "search",
                named("query").map(|query| format!("\"{query}\" on Web")),
            ),
            "call_mcp_tool" => (
                "execute",
                named("ToolName").map(|tool| format!("MCP Tool {tool}")),
            ),
            _ => ("other", None),
        };
        update["kind"] = kind.into();
        update["title"] = title.unwrap_or_else(|| format!("Run {name}")).into();
        if let Some((raw, content)) = self.output(&name, status == "failed") {
            update["rawOutput"] = raw;
            update["content"] = json!([content]);
        }
        update["rawInput"] = input;
        Some(update)
    }

    /// What the call gave, raw and to read.
    fn output(&self, name: &str, failed: bool) -> Option<(Value, Value)> {
        let result = inside(&self.payload, &[140, 2]);
        let detail = result.and_then(|result| inside(result, &[6]));
        let said = |text: String| {
            let content = json!({"type": "text", "text": text});
            json!({"type": "content", "content": content})
        };
        if name == "run_command" {
            let output = result
                .and_then(|result| text(result, &[1]))
                .unwrap_or_default();
            let mut raw = json!({ "output": output });
            let code = result
                .and_then(|result| inside(result, &[3, 10, 3]))
                .and_then(|shown| number(shown, 3))
                // A code of 0 isn't written.
                .or_else(|| Some(number(field(detail?, 2)?, 1).unwrap_or(0)));
            if let Some(code) = code {
                raw["exit_code"] = (code as i64).into();
            }
            return Some((raw, said(output)));
        }
        if failed {
            let error = text(&self.payload, &[31, 2])?;
            return Some((error.clone().into(), said(error)));
        }
        match name {
            "read_file" | "call_mcp_tool" => {
                let output = text(result?, &[1])?;
                Some((output.clone().into(), said(output)))
            }
            "edit_file" | "write_file" => Some((json!({}), changed(field(detail?, 2)?)?)),
            _ => None,
        }
    }
}

/// The change a `FileEdit` describes, which has every line of the file.
fn changed(edit: &[u8]) -> Option<Value> {
    const ADDED: u64 = 1;
    const DELETED: u64 = 2;
    const CREATED: u64 = 1;
    let path = text(edit, &[2])?;
    let (mut old, mut new) = (Vec::new(), Vec::new());
    fields(inside(edit, &[3, 3])?, 3, |line| {
        let said = String::from_utf8_lossy(field(line, 1).unwrap_or_default());
        let change = number(line, 2);
        if change != Some(ADDED) {
            old.push(said.clone());
        }
        if change != Some(DELETED) {
            new.push(said);
        }
        Some(())
    })?;
    let mut diff = json!({"type": "diff", "path": path, "newText": new.join("\n")});
    if number(edit, 1) != Some(CREATED) {
        diff["oldText"] = old.join("\n").into();
    }
    Some(diff)
}

/// `path` as it reads from `folder`.
fn from(folder: &Path, path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.into();
    }
    let shared = folder
        .components()
        .zip(path.components())
        .take_while(|(folder, path)| folder == path)
        .count();
    let up = folder
        .components()
        .skip(shared)
        .map(|_| Component::ParentDir);
    let relative: PathBuf = up.chain(path.components().skip(shared)).collect();
    if relative.as_os_str().is_empty() {
        ".".into()
    } else {
        relative
    }
}
