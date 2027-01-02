//! An OpenCode conversation, read from the database it keeps all of them in.
//!
//! A message is a row, and each piece of it (its text, a tool call with its
//! result) a row of its own. Both hold JSON.

use super::{History, HistoryPage};
use crate::chat::{
    COMPACTED_NOTICE, ChangeKind, CommandAction, DeliveryKind, FileChange, Item, ItemContent,
    Launch, Phase, Role, ToolStatus,
};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;
use std::sync::Arc;

/// How many messages make a page. The agent sends one for each step.
const PAGE_MESSAGES: usize = 40;

/// Where a message stands in its conversation: when it was made, then its ID.
type Place = (i64, String);

/// What was undone in the conversation is still there until the next prompt.
/// It starts at this message, or at a part of it.
struct Undone {
    message: String,
    part: Option<String>,
}

pub(super) struct Saved {
    connection: Connection,
    session: String,
    active_at: Option<u64>,
    undone: Option<Undone>,
    /// The oldest message read.
    oldest: Option<Place>,
}

struct Message {
    place: Place,
    data: Value,
}

impl Saved {
    pub(super) fn open(launch: &Launch) -> Result<Self, String> {
        let session = launch
            .session_id
            .clone()
            .ok_or("The conversation has no saved history yet")?;
        let missing = || "OpenCode has no saved transcript for this conversation".to_owned();
        let path = crate::agent::opencode::database(&launch.recipe)
            .filter(|path| path.is_file())
            .ok_or_else(missing)?;
        let open = || -> rusqlite::Result<Option<Self>> {
            let connection = crate::read_only_database::open(&path)?;
            let found = connection
                .query_row(
                    "SELECT time_updated, revert FROM session WHERE id = ?1",
                    [&session],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            Ok(found.map(|(updated, undone)| Self {
                connection,
                session: session.clone(),
                active_at: u64::try_from(updated).ok(),
                undone: undone
                    .and_then(|undone| serde_json::from_str::<Value>(&undone).ok())
                    .and_then(|undone| {
                        Some(Undone {
                            message: undone["messageID"].as_str()?.to_owned(),
                            part: undone["partID"].as_str().map(str::to_owned),
                        })
                    }),
                oldest: None,
            }))
        };
        open()
            .map_err(|error| unreadable(&error))?
            .ok_or_else(missing)
    }

    /// When it last changed, in Unix milliseconds.
    pub(super) fn active_at(&self) -> Option<u64> {
        self.active_at
    }

    /// The messages before the oldest one read, the newest first, and whether
    /// there are more before those. Only what is shown of one leaves the
    /// database: OpenCode keeps whole files beside what the person asked.
    fn messages(&self) -> rusqlite::Result<(Vec<Message>, bool)> {
        let (time, id) = self
            .oldest
            .as_ref()
            .map_or((i64::MAX, ""), |(time, id)| (*time, id.as_str()));
        let undone = self.undone.as_ref();
        let mut messages = self
            .connection
            .prepare_cached(
                "SELECT time_created, id, CASE WHEN json_valid(data) THEN json_object(
                   'role', json_extract(data, '$.role'),
                   'finish', json_extract(data, '$.finish'),
                   'time', json_extract(data, '$.time'),
                   'error', json_extract(data, '$.error'),
                   'summary', json(iif(json_type(data, '$.summary') = 'true', 'true', 'false'))
                 ) ELSE 'null' END FROM message
                 WHERE session_id = ?1 AND (time_created, id) < (?2, ?3)
                 AND (?4 IS NULL OR id < ?4 OR (?5 AND id = ?4))
                 ORDER BY time_created DESC, id DESC LIMIT ?6",
            )?
            .query_map(
                params![
                    self.session,
                    time,
                    id,
                    undone.map(|undone| &undone.message),
                    undone.is_some_and(|undone| undone.part.is_some()),
                    PAGE_MESSAGES + 1,
                ],
                |row| {
                    Ok(Message {
                        place: (row.get(0)?, row.get(1)?),
                        data: json(&row.get::<_, String>(2)?),
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = messages.len() > PAGE_MESSAGES;
        messages.truncate(PAGE_MESSAGES);
        Ok((messages, more))
    }

    fn items(&self, message: &Message) -> rusqlite::Result<Vec<Item>> {
        let id = &message.place.1;
        let before = self
            .undone
            .as_ref()
            .filter(|undone| undone.message == *id)
            .and_then(|undone| undone.part.as_deref());
        let mut parts = self.connection.prepare_cached(
            "SELECT id, data FROM part WHERE message_id = ?1 AND (?2 IS NULL OR id < ?2)
             ORDER BY id",
        )?;
        let parts = parts
            .query_map(params![id, before], |row| {
                Ok((row.get(0)?, json(&row.get::<_, String>(1)?)))
            })?
            .collect::<rusqlite::Result<Vec<(String, Value)>>>()?;
        Ok(show(message, &parts))
    }

    fn page(&mut self) -> rusqlite::Result<HistoryPage> {
        loop {
            let (messages, more) = self.messages()?;
            let mut items = Vec::new();
            for message in messages.iter().rev() {
                items.extend(self.items(message)?);
            }
            self.oldest = messages.into_iter().next_back().map(|last| last.place);
            if !items.is_empty() || !more {
                return Ok((Arc::new(items), more));
            }
        }
    }
}

impl History for Saved {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        self.oldest = None;
        self.page().map_err(|error| unreadable(&error))
    }

    fn earlier(&mut self) -> Result<HistoryPage, String> {
        self.page().map_err(|error| unreadable(&error))
    }
}

fn unreadable(error: &rusqlite::Error) -> String {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            "OpenCode is writing its conversations. Try again.".into()
        }
        _ => {
            tracing::warn!(%error, "Could not read OpenCode's database");
            "cagents couldn't read OpenCode's saved conversations".into()
        }
    }
}

/// What can't be read shows nothing, as what is new to cagents does.
fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_default()
}

/// What shows of `message`, whose pieces are `parts`.
fn show(message: &Message, parts: &[(String, Value)]) -> Vec<Item> {
    let (made, id) = &message.place;
    let data = &message.data;
    let made = u64::try_from(*made).ok();
    let ended = data["time"]["completed"].as_u64().or(made);
    let role = match data["role"].as_str() {
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        _ => return Vec::new(),
    };
    let item = |id: &str, role, started_at, at, content| Item {
        id: format!("opencode:{id}"),
        role,
        started_at,
        at,
        content,
    };
    // What the agent wrote in place of all that came before.
    if role == Role::Assistant && data["summary"] == true {
        let text = parts.iter().filter_map(|(_, part)| written(part));
        let content = ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: COMPACTED_NOTICE.into(),
            body: text.collect::<Vec<_>>().join("\n\n"),
        };
        return vec![item(id, Role::System, made, ended, content)];
    }
    let phase = if role == Role::Assistant && data["finish"] == "tool-calls" {
        Phase::Commentary
    } else {
        Phase::Final
    };
    let mut items = Vec::new();
    for (part, data) in parts {
        let content = match data["type"].as_str() {
            Some("text") => written(data).map(|text| ItemContent::Text {
                text: text.to_owned(),
                thinking: false,
                phase,
            }),
            Some("file") => image(data).or_else(|| attached(data)),
            Some("subtask") => subtask(data),
            Some("tool") => tool(data),
            _ => None,
        };
        let Some(content) = content else { continue };
        let time = if data["type"] == "tool" {
            &data["state"]["time"]
        } else {
            &data["time"]
        };
        let started = time["start"].as_u64().or(made);
        let at = time["end"].as_u64().or(started);
        items.push(item(part, role, started, at, content));
    }
    // The person stopping it is not a failure.
    let error = &data["error"];
    if error.is_object() && error["name"] != "MessageAbortedError" {
        let said = error["data"]["message"].as_str();
        let text = said.or(error["name"].as_str()).unwrap_or("OpenCode failed");
        let content = ItemContent::Text {
            text: text.to_owned(),
            thinking: false,
            phase: Phase::Final,
        };
        items.push(item(
            &format!("{id}:error"),
            Role::System,
            ended,
            ended,
            content,
        ));
    }
    items
}

/// The text of `part`, unless OpenCode itself added it for the model.
fn written(part: &Value) -> Option<&str> {
    if part["type"] != "text" || part["synthetic"] == true || part["ignored"] == true {
        return None;
    }
    part["text"].as_str().filter(|text| !text.trim().is_empty())
}

fn image(part: &Value) -> Option<ItemContent> {
    if !part["mime"].as_str()?.starts_with("image/") {
        return None;
    }
    let name = part["filename"].as_str().unwrap_or_default();
    Some(ItemContent::Image {
        path: name.to_owned(),
        description: if name.is_empty() { "Image" } else { name }.to_owned(),
        reference: None,
        steered: false,
    })
}

/// A file the person added, by its name.
fn attached(part: &Value) -> Option<ItemContent> {
    let url = part["url"].as_str().filter(|url| !url.starts_with("data:"));
    let name = part["filename"].as_str().filter(|name| !name.is_empty());
    said(name.or(url)?.to_owned())
}

/// A command the person gave, which another agent carries out.
fn subtask(part: &Value) -> Option<ItemContent> {
    let given = |field: &str| part[field].as_str().filter(|text| !text.is_empty());
    let command = given("command").map(|command| format!("/{command}"));
    let description = given("description").map(str::to_owned);
    let words: Vec<String> = command.into_iter().chain(description).collect();
    said(words.join(" "))
}

fn said(text: String) -> Option<ItemContent> {
    (!text.is_empty()).then_some(ItemContent::Text {
        text,
        thinking: false,
        phase: Phase::Final,
    })
}

fn tool(part: &Value) -> Option<ItemContent> {
    let name = part["tool"].as_str().filter(|name| !name.is_empty())?;
    let state = &part["state"];
    let (input, metadata) = (&state["input"], &state["metadata"]);
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let (status, output) = match state["status"].as_str() {
        Some("completed") => (ToolStatus::Succeeded, text(&state["output"])),
        Some("error") => (ToolStatus::Failed, text(&state["error"])),
        // It doesn't say whether that still runs or was cut off.
        _ => (ToolStatus::Ended, String::new()),
    };
    if name == "bash" && input["command"].is_string() {
        let exit_code = metadata["exit"]
            .as_i64()
            .and_then(|code| i32::try_from(code).ok());
        return Some(ItemContent::Command {
            label: text(&input["description"]),
            command: text(&input["command"]),
            working_directory: text(&input["workdir"]),
            action: CommandAction::Run,
            status: match exit_code {
                Some(code) if code != 0 => ToolStatus::Failed,
                _ => status,
            },
            exit_code,
            duration_ms: None,
            output,
        });
    }
    let changes = if status == ToolStatus::Succeeded {
        changes(name, input, metadata)
    } else {
        Vec::new()
    };
    if !changes.is_empty() {
        return Some(ItemContent::Changes { changes, status });
    }
    Some(ItemContent::Tool {
        name: name.to_owned(),
        input: if input.is_null() {
            String::new()
        } else {
            input.to_string()
        },
        output,
        status,
    })
}

/// The files an edit changed. A transcript names them without their patches.
fn changes(tool: &str, input: &Value, metadata: &Value) -> Vec<FileChange> {
    let change = |path: &str, kind| FileChange {
        path: path.to_owned(),
        kind,
        diff: String::new(),
        lines: Default::default(),
        patch_too_large: false,
    };
    match tool {
        "edit" | "write" => {
            let added = metadata["exists"] == false;
            let kind = if added {
                ChangeKind::Added
            } else {
                ChangeKind::Updated
            };
            let path = input["filePath"].as_str();
            path.map(|path| change(path, kind)).into_iter().collect()
        }
        "apply_patch" => metadata["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let path = file["filePath"].as_str()?;
                Some(match (file["type"].as_str(), file["movePath"].as_str()) {
                    (_, Some(moved)) => change(moved, ChangeKind::Renamed { from: path.into() }),
                    (Some("add"), _) => change(path, ChangeKind::Added),
                    (Some("delete"), _) => change(path, ChangeKind::Deleted),
                    _ => change(path, ChangeKind::Updated),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    const SESSION: &str = "ses_0dfd6c3f0ffeXhLkTnQ2mYdRzB";

    fn launch(home: &Path) -> Launch {
        Launch {
            provider: crate::agent::Provider::OpenCode,
            recipe: crate::model::LaunchRecipe {
                program: "opencode".into(),
                arguments: vec!["acp".into()],
                working_directory: "/work/project".into(),
                environment: [("HOME".to_owned(), home.to_string_lossy().into_owned())].into(),
                unset_environment: Default::default(),
            },
            session_id: Some(SESSION.into()),
            draft_model: None,
        }
    }

    /// The tables and columns read here, as OpenCode 1.17.13 makes them.
    fn database(home: &Path) -> Connection {
        let folder = home.join(".local/share/opencode");
        std::fs::create_dir_all(&folder).unwrap();
        let database = Connection::open(folder.join("opencode.db")).unwrap();
        database.pragma_update(None, "journal_mode", "wal").unwrap();
        database
            .execute_batch(
                "CREATE TABLE session (id text PRIMARY KEY, revert text, time_updated integer NOT NULL);
                 CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL,
                   time_created integer NOT NULL, data text NOT NULL);
                 CREATE TABLE part (id text PRIMARY KEY, message_id text NOT NULL,
                   session_id text NOT NULL, data text NOT NULL);",
            )
            .unwrap();
        database
            .execute("INSERT INTO session VALUES (?1, NULL, 9000)", [SESSION])
            .unwrap();
        database
    }

    fn message(database: &Connection, number: i64, data: Value, parts: &[Value]) {
        let id = format!("msg_{number:04}");
        database
            .execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
                params![id, SESSION, number * 10, data.to_string()],
            )
            .unwrap();
        for (index, part) in parts.iter().enumerate() {
            database
                .execute(
                    "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                    params![
                        format!("prt_{number:04}_{index}"),
                        id,
                        SESSION,
                        part.to_string()
                    ],
                )
                .unwrap();
        }
    }

    fn words(items: &[Item]) -> Vec<&str> {
        items
            .iter()
            .map(|item| match &item.content {
                ItemContent::Text { text, .. } => text.as_str(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn text(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    #[test]
    fn shows_what_was_said_and_done_without_what_opencode_added() {
        let home = crate::fixture_tempdir().unwrap();
        let database = database(home.path());
        message(
            &database,
            1,
            json!({"role": "user", "time": {"created": 10}, "summary": {"diffs": []}}),
            &[
                text("Fix the parser"),
                json!({"type": "text", "synthetic": true, "text": "Called the Read tool"}),
                json!({"type": "file", "mime": "image/png", "filename": "shot.png", "url": "data:image/png;base64,AA=="}),
                json!({"type": "file", "mime": "text/plain", "filename": "notes.txt", "url": "file:///notes.txt"}),
                json!({"type": "subtask", "command": "review", "description": "Look it over", "prompt": "Long"}),
            ],
        );
        message(
            &database,
            2,
            json!({"role": "assistant", "finish": "tool-calls", "time": {"created": 20, "completed": 90}}),
            &[
                json!({"type": "step-start"}),
                json!({"type": "reasoning", "text": "Hm", "time": {"start": 20, "end": 21}}),
                text("Looking"),
                json!({"type": "tool", "tool": "bash", "callID": "a", "state": {"status": "completed",
                    "input": {"command": "make test", "workdir": "/work"}, "output": "1 failed",
                    "metadata": {"exit": 2}, "time": {"start": 30, "end": 40}}}),
                json!({"type": "tool", "tool": "read", "callID": "b", "state": {"status": "error",
                    "input": {"filePath": "/work/gone.rs"}, "error": "File not found"}}),
                json!({"type": "tool", "tool": "apply_patch", "callID": "c", "state": {"status": "completed",
                    "input": {"patchText": "*** Begin Patch"}, "output": "Done", "metadata": {"files": [
                        {"filePath": "/work/new.rs", "type": "add"},
                        {"filePath": "/work/old.rs", "type": "move", "movePath": "/work/moved.rs"}]}}}),
                json!({"type": "tool", "tool": "edit", "callID": "d", "state": {"status": "completed",
                    "input": {"filePath": "/work/a.rs"}, "output": "Done", "metadata": {"diff": "x"}}}),
                json!({"type": "tool", "tool": "glob", "callID": "e", "state": {"status": "running",
                    "input": {"pattern": "*.rs"}}}),
                json!({"type": "a part from later", "text": "?"}),
            ],
        );
        message(
            &database,
            3,
            json!({"role": "assistant", "error": {"name": "APIError", "data": {"message": "Overloaded"}}}),
            &[text("Fix")],
        );
        message(
            &database,
            4,
            json!({"role": "assistant", "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}}}),
            &[],
        );
        message(
            &database,
            5,
            json!({"role": "assistant", "summary": true, "mode": "compaction", "finish": "stop"}),
            &[text("We fixed it")],
        );

        let mut saved = Saved::open(&launch(home.path())).unwrap();
        assert_eq!(saved.active_at(), Some(9000));
        let (items, earlier) = saved.newest().unwrap();
        assert!(!earlier);
        let [
            asked,
            shot,
            notes,
            command,
            looking,
            ran,
            missed,
            patched,
            edited,
            globbed,
            fix,
            failed,
            compacted,
        ] = &items[..]
        else {
            panic!("{items:#?}");
        };
        assert_eq!(asked.id, "opencode:prt_0001_0");
        assert_eq!((asked.role, asked.at), (Role::User, Some(10)));
        assert_eq!(words(std::slice::from_ref(asked)), ["Fix the parser"]);
        assert!(
            matches!(&shot.content, ItemContent::Image { description, .. } if description == "shot.png")
        );
        assert_eq!(words(std::slice::from_ref(notes)), ["notes.txt"]);
        assert_eq!(
            words(std::slice::from_ref(command)),
            ["/review Look it over"]
        );
        assert!(
            matches!(&looking.content, ItemContent::Text { text, phase: Phase::Commentary, .. } if text == "Looking")
        );
        // A message that isn't JSON doesn't hide the others.
        database
            .execute(
                "INSERT INTO message VALUES ('msg_0000', ?1, 5, 'not JSON')",
                [SESSION],
            )
            .unwrap();
        assert_eq!(saved.newest().unwrap().0.len(), items.len());
        assert_eq!((ran.started_at, ran.at), (Some(30), Some(40)));
        assert!(
            matches!(&ran.content, ItemContent::Command { command, exit_code: Some(2), status: ToolStatus::Failed, output, .. }
                if command == "make test" && output == "1 failed")
        );
        assert!(
            matches!(&missed.content, ItemContent::Tool { name, output, status: ToolStatus::Failed, .. }
                if name == "read" && output == "File not found")
        );
        let changed = |item: &Item| match &item.content {
            ItemContent::Changes { changes, .. } => changes
                .iter()
                .map(|change| (change.path.clone(), change.kind.clone()))
                .collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        let from = "/work/old.rs".into();
        assert_eq!(
            changed(patched),
            [
                ("/work/new.rs".into(), ChangeKind::Added),
                ("/work/moved.rs".into(), ChangeKind::Renamed { from }),
            ]
        );
        assert_eq!(
            changed(edited),
            [("/work/a.rs".into(), ChangeKind::Updated)]
        );
        assert!(matches!(
            &globbed.content,
            ItemContent::Tool {
                status: ToolStatus::Ended,
                ..
            }
        ));
        assert_eq!(words(std::slice::from_ref(fix)), ["Fix"]);
        assert_eq!(failed.role, Role::System);
        assert_eq!(words(std::slice::from_ref(failed)), ["Overloaded"]);
        assert!(crate::chat::is_compacted_notice(&compacted.content));
        assert!(
            matches!(&compacted.content, ItemContent::Delivery { body, .. } if body == "We fixed it")
        );
    }

    #[test]
    fn pages_go_back_to_the_start_and_leave_out_what_was_undone() {
        let home = crate::fixture_tempdir().unwrap();
        let database = database(home.path());
        let count = PAGE_MESSAGES as i64 + 2;
        for number in 1..=count {
            let parts = [text(&format!("{number}")), text("more")];
            message(&database, number, json!({"role": "user"}), &parts);
        }
        let read = || {
            let mut saved = Saved::open(&launch(home.path())).unwrap();
            let (newest, more) = saved.newest().unwrap();
            assert!(more);
            let (earlier, more) = saved.earlier().unwrap();
            assert!(!more);
            [words(&earlier), words(&newest)]
                .concat()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let whole: Vec<String> = (1..=count)
            .flat_map(|number| [number.to_string(), "more".to_owned()])
            .collect();
        assert_eq!(read(), whole);

        let undo = |undone: Value| {
            database
                .execute("UPDATE session SET revert = ?1", [undone.to_string()])
                .unwrap();
        };
        let last = format!("msg_{count:04}");
        undo(json!({"messageID": last, "partID": format!("prt_{count:04}_1")}));
        assert_eq!(read(), whole[..whole.len() - 1]);
        undo(json!({"messageID": last}));
        assert_eq!(read(), whole[..whole.len() - 2]);
    }

    #[test]
    fn a_conversation_opencode_does_not_have_says_so() {
        let home = crate::fixture_tempdir().unwrap();
        let refused = |launch: &Launch| Saved::open(launch).err().unwrap();
        let missing = "OpenCode has no saved transcript for this conversation";
        assert_eq!(refused(&launch(home.path())), missing);
        let _database = database(home.path());
        let mut other = launch(home.path());
        other.session_id = Some("ses_other".into());
        assert_eq!(refused(&other), missing);
    }
}
