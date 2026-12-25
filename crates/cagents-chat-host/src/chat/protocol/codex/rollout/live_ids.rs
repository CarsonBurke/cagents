//! The IDs the live chat gives what a rollout records.
//!
//! The live chat names an item after its turn and the app-server's own ID,
//! which the rollout holds in its turn items. A saved step is read from its
//! turn item, but a message is read from the response item beside it, whose
//! ID can differ or be missing, so the two are matched here. In a rollout
//! that is paginated a message is read from its turn item too. The same words
//! sent twice are matched only when each was recorded both ways. A record
//! that can't be matched keeps an ID of its own, by its turn and line: losing
//! a reader's place is better than taking them to another message.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use serde_json::Value;

use super::super::{failed_id, item_key, stopped_id};
use super::{RecordKind, content_text, line_id};
use crate::chat::protocol::{file_references, image_references};
use crate::chat::{Item, ItemContent, Role};

/// Follows a rollout's records, and then names the items read from them.
#[derive(Default)]
pub(super) struct LiveIds {
    turn: Option<Arc<str>>,
    /// What each line's item is called, by the line's number.
    names: HashMap<usize, Name>,
    /// The messages of the turn under way, as the model saw them.
    messages: Vec<Message>,
    /// The same messages as its turn items record them.
    recorded: Vec<Recorded>,
    /// The turn's compactions, likewise twice: by line, and by item ID.
    compacted: Vec<usize>,
    compactions: Vec<String>,
    /// The lines that say what failed the turn.
    failures: Vec<usize>,
    /// The steps that finished after their turn, which can have begun in
    /// records read separately.
    late: Vec<String>,
}

struct Name {
    turn: Arc<str>,
    /// The whole ID, where the live chat's is known.
    live: Option<String>,
    source: Source,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The turn item the app-server reports. One recorded again is the same
    /// step, as it is live.
    TurnItem,
    /// A message the person sent.
    Prompt,
    /// Anything else, which a turn item can also describe.
    Other,
}

impl Source {
    fn message(user: bool) -> Self {
        if user { Self::Prompt } else { Self::Other }
    }
}

/// The live chat's ID for a message, a person's by the `part` with its words.
fn message_id(turn: &str, id: &str, user: bool, part: usize) -> String {
    let id = item_key(turn, id);
    if user {
        format!("{id}/input/{part}")
    } else {
        id
    }
}

struct Message {
    line: usize,
    user: bool,
    id: Option<String>,
    text: String,
}

struct Recorded {
    message: Message,
    /// Which part of a person's message the live chat shows its words by.
    part: usize,
    /// The words sent with pictures. The model sees each picture between
    /// lines of Codex's own, so its message isn't the same text.
    beside_pictures: Vec<String>,
}

impl LiveIds {
    pub fn observe(&mut self, line: usize, kind: &RecordKind, payload: &Value) {
        let turn = nonempty(&payload["turn_id"])
            .map(Arc::from)
            .or_else(|| self.turn.clone());
        match kind {
            RecordKind::TurnStart => {
                self.settle();
                self.turn = nonempty(&payload["turn_id"]).map(Arc::from);
            }
            RecordKind::TurnEnd => {
                if payload["error"].is_object() {
                    self.turn = self.turn.take().or(turn);
                    self.failures.push(line);
                }
                self.settle();
            }
            RecordKind::Aborted => {
                self.settle();
                if let Some(turn) = turn {
                    self.name(line, &turn, Some(stopped_id(&turn)), Source::Other);
                }
            }
            RecordKind::Error if self.turn.is_some() => self.failures.push(line),
            RecordKind::Compacted if self.turn.is_some() => self.compacted.push(line),
            RecordKind::Message if self.turn.is_some() => {
                if let Some((role, ItemContent::Text { text, .. })) = super::message(payload) {
                    self.messages.push(Message {
                        line,
                        user: role == Role::User,
                        id: nonempty(&payload["id"]).map(str::to_owned),
                        text: text.trim().to_owned(),
                    });
                }
            }
            RecordKind::Item => self.turn_item(line, turn, &payload["item"]),
            RecordKind::AgentMessage => self.other(line, turn, &payload["id"]),
            // A direct tool's item carries the ID of the call that ran it.
            RecordKind::RawCall | RecordKind::PatchApplied => {
                self.other(line, turn, &payload["call_id"]);
            }
            _ => {}
        }
    }

    fn other(&mut self, line: usize, turn: Option<Arc<str>>, id: &Value) {
        if let Some(turn) = turn {
            let live = nonempty(id).map(|id| item_key(&turn, id));
            self.name(line, &turn, live, Source::Other);
        }
    }

    fn turn_item(&mut self, line: usize, turn: Option<Arc<str>>, item: &Value) {
        let Some(turn) = turn else {
            return;
        };
        let id = nonempty(&item["id"]);
        let user = match item["type"].as_str() {
            Some("UserMessage") => true,
            Some("AgentMessage") => false,
            Some("ContextCompaction") => {
                if self.turn.as_ref() == Some(&turn)
                    && let Some(id) = id
                {
                    self.compactions.push(item_key(&turn, id));
                }
                return;
            }
            _ => {
                let live = id.map(|id| item_key(&turn, id));
                if self.turn.as_ref() != Some(&turn) {
                    self.late.extend(live.clone());
                }
                self.name(line, &turn, live, Source::TurnItem);
                return;
            }
        };
        let content = &item["content"];
        let (part, beside_pictures) = if user {
            prompt_parts(content)
        } else {
            Default::default()
        };
        // Only a paginated rollout shows the message by this line.
        let live = id.map(|id| message_id(&turn, id, user, part));
        self.name(line, &turn, live, Source::message(user));
        // An item that finishes after its turn describes no message of the
        // one under way.
        let Some(id) = id.filter(|_| self.turn.as_ref() == Some(&turn)) else {
            return;
        };
        if self
            .recorded
            .iter()
            .any(|other| other.message.user == user && other.message.id.as_deref() == Some(id))
        {
            return;
        }
        self.recorded.push(Recorded {
            message: Message {
                line,
                user,
                id: Some(id.to_owned()),
                text: content_text(content).trim().to_owned(),
            },
            part,
            beside_pictures,
        });
    }

    fn name(&mut self, line: usize, turn: &Arc<str>, live: Option<String>, source: Source) {
        let turn = Arc::clone(turn);
        self.names.insert(line, Name { turn, live, source });
    }

    /// Ends the turn under way: all that names its messages has been read.
    fn settle(&mut self) {
        let messages = std::mem::take(&mut self.messages);
        let recorded = std::mem::take(&mut self.recorded);
        let compacted = std::mem::take(&mut self.compacted);
        let compactions = std::mem::take(&mut self.compactions);
        let failures = std::mem::take(&mut self.failures);
        let Some(turn) = self.turn.take() else {
            return;
        };
        let matched = matched(&messages, &recorded);
        for message in &messages {
            let (id, part) = match matched.get(&message.line) {
                Some(recorded) => (recorded.message.id.as_deref(), recorded.part),
                None => (message.id.as_deref(), 0),
            };
            let live = id.map(|id| message_id(&turn, id, message.user, part));
            self.name(message.line, &turn, live, Source::message(message.user));
        }
        let paired = compacted.len() == compactions.len();
        let mut compactions = compactions.into_iter().filter(|_| paired);
        for line in compacted {
            self.name(line, &turn, compactions.next(), Source::Other);
        }
        // The live chat says once what failed a turn: the last thing that did.
        let last = failures.last().copied();
        for line in failures {
            let live = (Some(line) == last).then(|| failed_id(&turn));
            self.name(line, &turn, live, Source::Other);
        }
    }

    /// Gives each item, read from the line beside it, the live chat's ID.
    /// One outside any turn keeps the ID it has in the rollout. `late` holds
    /// the steps read so far that finished after their turn: a rollout is read
    /// from its end, so the calls that began them come later and need IDs of
    /// their own.
    pub fn apply(mut self, rows: Vec<(usize, Item)>, late: &mut HashSet<String>) -> Vec<Item> {
        self.settle();
        late.extend(std::mem::take(&mut self.late));
        // A call can share its ID with the turn item that describes it.
        let mut taken: HashSet<String> = rows
            .iter()
            .filter_map(|(line, _)| self.names.get(line))
            .filter(|name| name.source == Source::TurnItem)
            .filter_map(|name| name.live.clone())
            .collect();
        rows.into_iter()
            .map(|(line, mut item)| {
                if let Some(name) = self.names.remove(&line) {
                    let live = name.live.filter(|id| {
                        name.source == Source::TurnItem
                            || (!late.contains(id) && taken.insert(id.clone()))
                    });
                    item.id = live.unwrap_or_else(|| {
                        let own = item_key(&name.turn, &line_id(line));
                        if name.source == Source::Prompt {
                            format!("{own}/input/0")
                        } else {
                            own
                        }
                    });
                }
                item
            })
            .collect()
    }
}

/// The turn item that records each message, by the message's line.
fn matched<'a>(messages: &'a [Message], recorded: &'a [Recorded]) -> HashMap<usize, &'a Recorded> {
    let mut found: HashMap<usize, &Recorded> = HashMap::new();
    let mut used = HashSet::new();
    let keys: [fn(&Message) -> Option<&str>; 2] = [
        |message| message.id.as_deref(),
        |message| (!message.text.is_empty()).then_some(message.text.as_str()),
    ];
    for key in keys {
        let mut alike: HashMap<_, (Vec<usize>, Vec<&Recorded>)> = HashMap::new();
        for message in messages {
            if !found.contains_key(&message.line)
                && let Some(key) = key(message)
            {
                let (lines, _) = alike.entry((message.user, key)).or_default();
                lines.push(message.line);
            }
        }
        for item in recorded {
            if !used.contains(&item.message.line)
                && let Some(key) = key(&item.message)
                && let Some((_, items)) = alike.get_mut(&(item.message.user, key))
            {
                items.push(item);
            }
        }
        for (lines, items) in alike.into_values() {
            if lines.len() == items.len() {
                used.extend(items.iter().map(|item| item.message.line));
                found.extend(lines.into_iter().zip(items));
            }
        }
    }
    // What is left can be a message with pictures. Only one message may hold
    // its words, and that one no other's.
    let mut holding: HashMap<usize, Vec<&Recorded>> = HashMap::new();
    for item in recorded {
        let words = &item.beside_pictures;
        if words.is_empty() || used.contains(&item.message.line) {
            continue;
        }
        let mut held = messages.iter().filter(|message| {
            message.user
                && !found.contains_key(&message.line)
                && words.iter().all(|words| message.text.contains(words))
        });
        if let (Some(message), None) = (held.next(), held.next()) {
            holding.entry(message.line).or_default().push(item);
        }
    }
    for (line, items) in holding {
        if let [item] = items[..] {
            found.insert(line, item);
        }
    }
    found
}

/// Where the live chat shows the words of a person's message, or its first
/// picture where it has none, and those words if pictures came with them. It
/// leaves out the caption cagents puts before a picture.
fn prompt_parts(content: &Value) -> (usize, Vec<String>) {
    let parts = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let picture = parts.iter().position(is_picture);
    let mut words = parts.iter().enumerate().filter_map(|(at, part)| {
        let text = part["text"].as_str().map(str::trim)?;
        let caption = parts
            .get(at + 1)
            .and_then(picture_source)
            .is_some_and(|source| image_references::claims(text, &source));
        (!text.is_empty() && !caption).then(|| (at, text.to_owned()))
    });
    let Some((first, text)) = words.next() else {
        return (picture.unwrap_or_default(), Vec::new());
    };
    let beside_pictures = if picture.is_some() {
        std::iter::once(text)
            .chain(words.map(|(_, text)| text))
            .collect()
    } else {
        Vec::new()
    };
    (first, beside_pictures)
}

fn is_picture(part: &Value) -> bool {
    matches!(
        part["type"].as_str(),
        Some("Image" | "image" | "LocalImage" | "local_image" | "localImage")
    )
}

/// Where a part's picture is: inline, in a file, or in a file named in words.
fn picture_source(part: &Value) -> Option<String> {
    if is_picture(part) {
        ["path", "image_url", "url"]
            .iter()
            .find_map(|key| part[key].as_str())
            .map(str::to_owned)
    } else {
        file_references::path(part["text"].as_str()?)
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(payload: Value) -> Value {
        json!({"type":"event_msg","payload":payload})
    }

    fn started(turn: &str) -> Value {
        event(json!({"type":"task_started","turn_id":turn}))
    }

    fn recorded(turn: &str, item: Value) -> Value {
        event(json!({"type":"item_completed","turn_id":turn,"item":item}))
    }

    fn message(role: &str, text: &str) -> Value {
        json!({"type":"response_item","payload":{"type":"message","role":role,
            "content":[{"type":"input_text","text":text}]}})
    }

    fn recorded_message(kind: &str, id: &str, text: &str) -> Value {
        recorded(
            "t",
            json!({"type":kind,"id":id,"content":[{"type":"text","text":text}]}),
        )
    }

    fn ids(records: &[Value]) -> Vec<String> {
        ids_of(records, false)
    }

    fn ids_of(records: &[Value], paginated: bool) -> Vec<String> {
        let rollout: String = records.iter().map(|record| format!("{record}\n")).collect();
        let mut ids = LiveIds::default();
        let rows = super::super::parse_rows(
            rollout.as_bytes(),
            0,
            paginated,
            &super::super::Stops::default(),
            Some(&mut ids),
        );
        ids.apply(rows, &mut HashSet::new())
            .into_iter()
            .map(|item| item.id)
            .collect()
    }

    #[test]
    fn the_same_words_match_only_when_each_was_recorded_both_ways() {
        let twice = [
            started("t"),
            message("user", "Go on"),
            recorded_message("UserMessage", "u1", "Go on"),
            message("user", "Go on"),
        ];
        assert_eq!(ids(&twice), ["t/line-1/input/0", "t/line-3/input/0"]);
        let mut both = twice.to_vec();
        both.push(recorded_message("UserMessage", "u2", "Go on"));
        assert_eq!(ids(&both), ["t/u1/input/0", "t/u2/input/0"]);
        // The agent saying it too is another message.
        both.push(message("assistant", "Go on"));
        assert_eq!(ids(&both)[2], "t/line-5");
    }

    #[test]
    fn a_paginated_rollout_names_messages_by_their_items() {
        let records = [
            started("t"),
            message("user", "Go on"),
            recorded_message("UserMessage", "u1", "Go on"),
            recorded_message("UserMessage", "u2", "Go on"),
            message("assistant", "Done"),
            recorded_message("AgentMessage", "a1", "Done"),
            recorded("t", json!({"type":"Plan","id":"p1","text":"1. Look"})),
            // One recorded again can't share the ID.
            recorded_message("AgentMessage", "a1", "Done"),
        ];
        assert_eq!(
            ids_of(&records, true),
            ["t/u1/input/0", "t/u2/input/0", "t/a1", "t/p1", "t/line-7"]
        );
    }

    #[test]
    fn a_message_with_pictures_is_found_by_its_words() {
        let sent = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"<image name=[Image #1]>"},
            {"type":"input_image","image_url":"data:image/png;base64,AA"},
            {"type":"input_text","text":"</image>"},
            {"type":"input_text","text":"What is this?"}]}});
        let item = |id: &str| {
            recorded(
                "t",
                json!({"type":"UserMessage","id":id,"content":[
                    {"type":"local_image","path":"/tmp/shot.png"},
                    {"type":"text","text":"What is this?"}]}),
            )
        };
        let mut records = vec![started("t"), sent.clone(), item("u1")];
        assert_eq!(ids(&records), ["t/u1/input/1"]);
        // Two that hold the same words can't be told apart.
        records.extend([sent, item("u2")]);
        assert_eq!(ids(&records), ["t/line-1/input/0", "t/line-3/input/0"]);
    }

    #[test]
    fn a_call_never_shares_the_id_of_the_item_beside_it() {
        let call = json!({"type":"response_item","payload":{"type":"function_call",
            "call_id":"call","name":"update_plan","arguments":"{}"}});
        let records = [
            started("t"),
            call.clone(),
            recorded(
                "t",
                json!({"type":"CommandExecution","id":"call","command":["make"],"status":"completed"}),
            ),
            call.clone(),
            started("later"),
            call,
        ];
        assert_eq!(
            ids(&records),
            ["t/line-1", "t/call", "t/line-3", "later/call"]
        );
    }

    #[test]
    fn a_step_belongs_to_the_turn_that_began_it() {
        let step = json!({"type":"Extension","id":"step","kind":"plan"});
        let records = [
            message("user", "Copied from the parent"),
            started("t"),
            event(json!({"type":"task_complete","turn_id":"t"})),
            started("later"),
            recorded("t", step),
        ];
        assert_eq!(ids(&records), ["line-0", "t/step"]);
    }

    #[test]
    fn a_failed_turn_is_named_once_by_the_last_thing_that_failed_it() {
        let records = [
            started("t"),
            event(json!({"type":"error","message":"First"})),
            event(json!({"type":"task_complete","turn_id":"t","error":{"message":"Second"}})),
        ];
        assert_eq!(ids(&records), ["t/line-1", "codex-notice:failed:t"]);
    }
}
