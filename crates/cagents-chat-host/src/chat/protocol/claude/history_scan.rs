//! Reads a transcript record for its place in the history index.
//!
//! Most of a transcript is what tools were given and what they returned,
//! which the index has no use for. Building all of it as a [`Value`] only to
//! drop it was most of the time a long conversation took to open.
use super::*;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// `line` as `serde_json` reads it into a [`Value`], holding only the fields
/// that [`History::index_from`] and what it calls look at. Anything else is
/// left out where it is a field, and is null or empty where it is not, so a
/// helper that starts to read another field needs it named in
/// [`Keep::field`].
///
/// It fails on exactly the lines a whole read fails on: the index then never
/// names a record that can't be read once it is shown.
pub(super) fn record(line: &[u8]) -> serde_json::Result<Value> {
    #[cfg(test)]
    if READS.get() == Reads::Whole {
        return serde_json::from_slice(line);
    }
    let mut json = serde_json::Deserializer::from_slice(line);
    Keep::Record
        .deserialize(&mut json)
        .and_then(|record| json.end().map(|()| record))
        // Damaged, or written in a way only a whole read understands.
        .or_else(|_| serde_json::from_slice(line))
}

/// What is kept of a value, by where in the record it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Checked, as every value is, and dropped.
    Nothing,
    /// A string, number, boolean or null.
    Scalar,
    Everything,
    Record,
    Message,
    /// A message's content: its text, or its blocks.
    Content,
    Block,
    /// An Agent call's input. Other tools' is never looked at, but a block
    /// can name its tool after it.
    Input,
    /// A tool result's content: its text, or its parts.
    Parts,
    Part,
    /// A tool's structured result.
    Outcome,
    Attachment,
}

impl Keep {
    fn field(self, name: &str) -> Self {
        match (self, name) {
            (Self::Everything, _) => Self::Everything,
            (Self::Record, "message") => Self::Message,
            (Self::Record, "attachment") => Self::Attachment,
            (Self::Record, "toolUseResult" | "tool_use_result") => Self::Outcome,
            (Self::Record, "origin" | "supersedes" | "retracted_message_uuids")
            | (Self::Attachment, "origin") => Self::Everything,
            (Self::Message, "content") | (Self::Attachment, "prompt") => Self::Content,
            (Self::Block, "input") => Self::Input,
            (Self::Block, "content") => Self::Parts,
            (
                Self::Record,
                "type"
                | "subtype"
                | "uuid"
                | "parentUuid"
                | "logicalParentUuid"
                | "sessionId"
                | "isSidechain"
                | "teamName"
                | "parent_tool_use_id"
                | "isMeta"
                | "isCompactSummary"
                | "repeatsCompactSummary"
                | "turnOrigin"
                | "promptSource"
                | "wakeupSource"
                | "sourceToolUseID"
                | "operation"
                | "content",
            )
            | (Self::Message, "id")
            | (Self::Block, "type" | "text" | "id" | "name" | "tool_use_id" | "is_error")
            | (Self::Input, "name" | "description" | "subagent_type" | "run_in_background")
            | (Self::Part, "type" | "text" | "tool_name")
            | (Self::Outcome, "status" | "agentId" | "backgroundTaskId" | "taskId")
            | (Self::Attachment, "type" | "commandMode" | "source_uuid" | "isMeta") => Self::Scalar,
            _ => Self::Nothing,
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Everything => Self::Everything,
            Self::Content => Self::Block,
            Self::Parts => Self::Part,
            _ => Self::Nothing,
        }
    }
}

/// Everything goes through `deserialize_any`, as it does for a [`Value`], so
/// what is dropped is checked as what is kept.
impl<'de> DeserializeSeed<'de> for Keep {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Keep {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(if self == Self::Nothing {
            Value::Null
        } else {
            value.into()
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<Value, A::Error> {
        let keep = self.element();
        let mut kept = Vec::new();
        while let Some(element) = elements.next_element_seed(keep)? {
            if keep != Self::Nothing {
                kept.push(element);
            }
        }
        Ok(kept.into())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut kept = serde_json::Map::new();
        while let Some((name, keep)) = fields.next_key_seed(Field(self))? {
            let value = fields.next_value_seed(keep)?;
            if let Some(name) = name {
                kept.insert(name, value);
            }
        }
        Ok(kept.into())
    }
}

/// A field's name in a value kept as the [`Keep`], if the field is kept, and
/// what to keep of it.
struct Field(Keep);

impl<'de> DeserializeSeed<'de> for Field {
    type Value = (Option<String>, Keep);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for Field {
    type Value = (Option<String>, Keep);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<Self::Value, E> {
        // `serde_json` reads an object that opens with this as JSON in a
        // string. Nothing writes one; a whole read decides what it is.
        if name == "$serde_json::private::RawValue" {
            return Err(E::custom("raw JSON"));
        }
        let keep = self.0.field(name);
        Ok(((keep != Keep::Nothing).then(|| name.to_owned()), keep))
    }
}

/// How [`record`] reads in this thread's tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reads {
    /// An index is made both ways and compared, so every transcript a test
    /// indexes checks the names in [`Keep::field`].
    Both,
    Kept,
    Whole,
}

#[cfg(test)]
thread_local! {
    pub(super) static READS: std::cell::Cell<Reads> =
        const { std::cell::Cell::new(Reads::Both) };
}

/// Fails where the index of `kept` fields is not the one `whole` records make.
#[cfg(test)]
pub(super) fn assert_same(kept: &History, whole: &History) {
    macro_rules! same {
        ($($field:ident),*) => {
            $(assert_eq!(kept.$field, whole.$field, stringify!($field));)*
        };
    }
    same!(
        chain,
        offset,
        blocked_calls,
        agent_tools,
        agent_raw_tools,
        agent_ids,
        agent_addresses,
        agent_labels,
        agent_status,
        failed_launches,
        latest_prompt,
        latest_turn,
        opening_title,
        plan_call_sites,
        plan_result_records,
        background_agent_tools,
        call_outcomes,
        result_calls,
        steers,
        stop_markers,
        update_stops,
        stopped_tools,
        unavailable_results,
        tool_identities,
        damaged,
        oversized,
        marked
    );
    let tail = |history: &History| {
        let tail = history.tail.as_ref()?;
        let message = tail.message.clone();
        Some((tail.at, tail.end, tail.after.clone(), message, tail.visible))
    };
    assert_eq!(tail(kept), tail(whole));
    let ending = |history: &History| {
        let ending = history.ending.as_ref()?;
        Some((ending.calls.clone(), ending.first_message.clone()))
    };
    assert_eq!(ending(kept), ending(whole));
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "00000000-0000-4000-8000-000000000001";

    /// What `keep` keeps of a value read whole.
    fn kept(value: Value, keep: Keep) -> Value {
        match value {
            Value::String(_) if keep == Keep::Nothing => Value::Null,
            Value::Array(_) if keep.element() == Keep::Nothing => json!([]),
            Value::Array(elements) => elements
                .into_iter()
                .map(|element| kept(element, keep.element()))
                .collect(),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .filter(|(name, _)| keep.field(name) != Keep::Nothing)
                    .map(|(name, value)| {
                        let keep = keep.field(&name);
                        (name, kept(value, keep))
                    })
                    .collect(),
            ),
            value => value,
        }
    }

    #[test]
    fn a_record_is_what_a_whole_read_keeps_and_fails_where_it_fails() {
        let nested = |depth: usize| {
            format!(
                r#"{{"uuid":"deep","unread":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let mut lines: Vec<Vec<u8>> = [
            r#"{"type":"user","uuid":"a","parentUuid":null,"message":{"role":"user","content":"Hi"}}"#,
            // The type comes last, and a field is given twice.
            r#"{"uuid":"a","message":{"content":[{"input":{"command":"ls","name":"x"},"id":"t","type":"tool_use"}]},"uuid":"b","type":"assistant"}"#,
            // An escaped name is the same field.
            r#"{"\u0075uid":"a","ty\u0070e":"user"}"#,
            // Fields of another shape than usual.
            r#"{"uuid":{"a":1},"message":["x",{"content":"y"}],"origin":"peer","toolUseResult":"text","isMeta":"true"}"#,
            r#"{"message":{"content":["bare",7,null,{"content":{"text":"object"}}]},"attachment":[1]}"#,
            r#"{"origin":{"kind":"peer","from":["kept",{"whole":1.5}]},"supersedes":["a","b"]}"#,
            r#"[{"uuid":"a"}]"#,
            r#""text""#,
            "7",
            "null",
            // What a whole read refuses, in fields that are not kept too.
            r#"{"unread":"\ud800"}"#,
            r#"{"unread":1e999}"#,
            r#"{"unread":"a"#,
            r#"{"unread":01}"#,
            r#"{"unread":[1,]}"#,
            r#"{"uuid":"a"} {"uuid":"b"}"#,
            r#"{"uuid":"a"}   "#,
            r#"{"$serde_json::private::RawValue":"{\"uuid\":\"a\"}"}"#,
            r#"{"unread":{"$serde_json::private::RawValue":"not JSON"}}"#,
        ]
        .into_iter()
        .map(|line| line.as_bytes().to_vec())
        .collect();
        lines.extend([125, 126, 127, 128].map(|depth| nested(depth).into_bytes()));
        lines.push(b"{\"unread\":\"\xff\"}".to_vec());
        for line in lines {
            let text = String::from_utf8_lossy(&line);
            match (record(&line), serde_json::from_slice::<Value>(&line)) {
                (Ok(read), Ok(whole)) => {
                    // The raw JSON a whole read finds is not cut down.
                    if !text.contains("RawValue") {
                        assert_eq!(read, kept(whole, Keep::Record), "{text}");
                    } else {
                        assert_eq!(read, whole, "{text}");
                    }
                }
                (Err(_), Err(_)) => {}
                (read, whole) => panic!("{text}: {read:?} but whole {whole:?}"),
            }
        }
    }

    /// Records of every kind the index looks into.
    fn transcript() -> Vec<Value> {
        let user =
            |content: Value| json!({"type":"user","message":{"role":"user","content":content}});
        let assistant = |id: &str, content: Value| json!({"type":"assistant","message":{"id":id,"role":"assistant","content":content}});
        let with = |mut record: Value, fields: Value| {
            for (name, value) in fields.as_object().unwrap() {
                record[name] = value.clone();
            }
            record
        };
        let result = |tool: &str, content: Value, error: bool| {
            user(
                json!([{"type":"tool_result","tool_use_id":tool,"content":content,"is_error":error}]),
            )
        };
        let queued = |mode: &str, kind: &str, prompt: Value| {
            json!({"type":"attachment","attachment":{
                "type":"queued_command","commandMode":mode,"origin":{"kind":kind,"from":"worker","name":"Worker"},
                "source_uuid":format!("source-{mode}-{kind}"),"prompt":prompt,"isMeta":false,
            }})
        };
        let mut hidden = queued("prompt", "human", json!("Not the reader's"));
        hidden["attachment"]["isMeta"] = json!(true);
        // Its own source, or it would go as another record of a prompt below.
        hidden["attachment"]["source_uuid"] = json!("source-hidden");
        let notice = "<task-notification>\n<task-id>t1</task-id>\n<tool-use-id>bash</tool-use-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>";
        vec![
            user(json!("First prompt")),
            assistant(
                "m1",
                json!([{"type":"thinking","thinking":"hm"},{"type":"text","text":"Reading"}]),
            ),
            assistant(
                "m1",
                json!([{"type":"tool_use","id":"bash","name":"Bash","input":{"command":"ls","description":"List"}}]),
            ),
            with(
                result("bash", json!("a\nb"), false),
                json!({"toolUseResult":{"stdout":"a\nb","backgroundTaskId":"t1"}}),
            ),
            assistant(
                "m2",
                json!([{"type":"tool_use","id":"agent","name":"Agent","input":{"description":"Look","subagent_type":"Explore","prompt":"Go","run_in_background":true}}]),
            ),
            with(
                result(
                    "agent",
                    json!([{"type":"text","text":"Started\nagentId: abc rest"}]),
                    false,
                ),
                json!({"toolUseResult":{"status":"async_launched","agentId":"abc"}}),
            ),
            assistant(
                "m3",
                json!([{"type":"tool_use","id":"todo","name":"TodoWrite","input":{"todos":[{"content":"One","status":"pending"}]}}]),
            ),
            result(
                "todo",
                json!([{"type":"tool_reference","tool_name":"X"}]),
                false,
            ),
            assistant(
                "m4",
                json!([{"type":"tool_use","id":"edit","name":"Edit","input":{"file_path":"/a"}}]),
            ),
            result(
                "edit",
                json!("The user doesn't want to proceed with this tool use. Stop."),
                true,
            ),
            user(json!([{"type":"text","text":"[Request interrupted by user]"}])),
            assistant(
                "m5",
                json!([{"type":"tool_use","id":"skill","name":"Skill","input":{"skill":"x"}}]),
            ),
            result("skill", json!("Launching"), false),
            with(
                user(
                    json!([{"type":"text","text":"Base directory for this skill: /skills/x\n\nDo it"}]),
                ),
                json!({"isMeta":true,"sourceToolUseID":"skill"}),
            ),
            with(
                user(json!("Stop hook feedback:\nNot yet")),
                json!({"isMeta":true}),
            ),
            user(
                json!([{"type":"image","source":{"type":"base64","data":"AAAA"}},{"type":"text","text":"See this"}]),
            ),
            queued("prompt", "human", json!("Also this")),
            queued(
                "prompt",
                "peer",
                json!([{"type":"text","text":"From a peer"}]),
            ),
            queued("task-notification", "task-notification", json!(notice)),
            json!({"type":"queue-operation","operation":"enqueue","content":notice}),
            with(
                user(json!(notice)),
                json!({"origin":{"kind":"task-notification"}}),
            ),
            with(
                user(json!("Check the build")),
                json!({"turnOrigin":"scheduled","wakeupSource":"loop_wakeup","isMeta":true}),
            ),
            with(user(json!("In a subagent")), json!({"isSidechain":true})),
            with(user(json!("In a team")), json!({"teamName":"team"})),
            json!({"type":"system","subtype":"task_notification","message":{"content":""}}),
            json!({"type":"system","subtype":"compact_boundary","parentUuid":null,"logicalParentUuid":"r-20"}),
            with(user(json!("The summary")), json!({"isCompactSummary":true})),
            user(json!(
                "<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>"
            )),
            with(
                user(json!(
                    "<local-command-stdout>The summary</local-command-stdout>"
                )),
                json!({"repeatsCompactSummary":true}),
            ),
            assistant("m6", json!([{"type":"text","text":"Withdrawn"}])),
            json!({"type":"system","subtype":"model_refusal_fallback","retracted_message_uuids":["r-29"]}),
            assistant("m7", json!([{"type":"text","text":"Final"}])),
            hidden,
            json!({"type":"custom-title","customTitle":"A name"}),
        ]
    }

    #[test]
    fn the_index_is_the_one_whole_reads_make() {
        let mut bytes = Vec::new();
        let records = transcript();
        for (index, mut record) in records.iter().cloned().enumerate() {
            record["uuid"] = json!(format!("r-{index}"));
            record["sessionId"] = json!(SESSION);
            // Some messages leave their parent out, as older ones did.
            let omitted = index % 5 == 0 && matches!(string(&record, "type"), "user" | "assistant");
            if index > 0 && !omitted && record.get("parentUuid").is_none() {
                record["parentUuid"] = json!(format!("r-{}", index - 1));
            }
            serde_json::to_writer(&mut bytes, &record).unwrap();
            bytes.push(b'\n');
            if index == 12 {
                bytes.extend_from_slice(
                    br#"{"type":"assistant","uuid":"cut","message":{"content":"#,
                );
            }
        }
        // A record written again, and one a crash cut short.
        let mut again = records[4].clone();
        again["uuid"] = json!("r-4");
        again["parentUuid"] = json!("r-1");
        serde_json::to_writer(&mut bytes, &again).unwrap();
        bytes.extend_from_slice(b"\n{\"type\":\"user\",\"uuid\":\"tail\"");
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        // It is compared as it is made.
        let index = History::index(file, SESSION).unwrap();
        // The records reached what the index is made of.
        assert!(index.chain.len() > 8 && index.tail.is_some());
        assert!(!index.agent_labels.is_empty() && !index.call_outcomes.is_empty());
        assert!(!index.plan_call_sites.is_empty() && index.damaged > 0);
    }

    /// Three quarters of a long transcript is what tools returned.
    #[test]
    #[ignore = "timing; run explicitly on fw16 with --ignored --nocapture"]
    fn measure_indexing_a_long_transcript() {
        use std::io::{BufWriter, Write as _};

        let mut file = tempfile::tempfile().unwrap();
        let mut writer = BufWriter::new(&mut file);
        let output = "    let total = \"items\\n\"; // a line of output\n".repeat(200);
        let edit = "fn work() -> usize { 7 }\n".repeat(60);
        let mut parent = Value::Null;
        for index in 0..6_000 {
            for (kind, content) in [
                (
                    "assistant",
                    json!([{"type":"text","text":"Reading the next file."}]),
                ),
                (
                    "assistant",
                    json!([{"type":"tool_use","id":format!("t-{index}"),"name":"Edit",
                    "input":{"file_path":"/work/a.rs","old_string":edit,"new_string":edit}}]),
                ),
                (
                    "user",
                    json!([{"type":"tool_result","tool_use_id":format!("t-{index}"),"content":output}]),
                ),
            ] {
                let uuid = format!("{kind}-{index}-{}", content[0]["type"]);
                let mut record = json!({"type":kind,"uuid":uuid,"parentUuid":parent,
                    "sessionId":SESSION,"message":{"id":uuid,"role":kind,"content":content}});
                if kind == "user" {
                    record["toolUseResult"] =
                        json!({"stdout":output,"structuredPatch":[{"lines":[edit]}]});
                }
                serde_json::to_writer(&mut writer, &record).unwrap();
                writer.write_all(b"\n").unwrap();
                parent = json!(uuid);
            }
        }
        writer.flush().unwrap();
        drop(writer);
        let megabytes = file.metadata().unwrap().len() / 1_000_000;
        for round in 0..3 {
            for reads in [Reads::Whole, Reads::Kept] {
                READS.set(reads);
                let started = std::time::Instant::now();
                let index = History::index(file.try_clone().unwrap(), SESSION).unwrap();
                let took = started.elapsed();
                READS.set(Reads::Both);
                assert_eq!(index.chain.len(), 18_000);
                eprintln!("{megabytes} MB, round {round}, {reads:?}: {took:?}");
            }
        }
    }
}
