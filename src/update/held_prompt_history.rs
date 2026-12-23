//! Whether prompts held for a conversation were already sent to it, read from
//! the provider's own saved history.
use super::resume_point::open_native_history;
use crate::{
    agent::Provider,
    chat::{Session, TranscriptPart},
    model::HeldPromptAnchor,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read},
};

const HISTORY_LIMIT: u64 = 256 * 1024 * 1024;
const RECORD_LIMIT: u64 = 8 * 1024 * 1024;
const CLAUDE_INDEX_LIMIT: usize = 200_000;

/// What a conversation says of prompts held for it. Only the first two are
/// an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// The conversation has them, after where they were held.
    Sent,
    /// The conversation has moved past where they were held, or not moved,
    /// without them.
    NotSent,
    /// Something after where they were held may be them, so sending them is
    /// the reader's to decide, whatever else the conversation shows.
    Unclear,
    /// Its history couldn't be read, so something else may still say.
    #[serde(other)]
    Unknown,
}

/// What a conversation shows after where a prompt was held, gathered from its
/// messages in order.
pub struct Evidence<'a> {
    prompt: &'a str,
    /// Whether the prompt went with files, which a message may show without
    /// naming them.
    attachments: bool,
    whole: bool,
    unclear: bool,
    inputs: bool,
}

impl<'a> Evidence<'a> {
    pub fn new(prompt: &'a str, attachments: bool) -> Self {
        Self {
            prompt,
            attachments,
            whole: false,
            unclear: false,
            inputs: false,
        }
    }

    /// Reads one of the reader's messages, whose `text` may be only its
    /// beginning where it is not `complete`.
    pub fn input(&mut self, text: &str, complete: bool) {
        self.inputs = true;
        if self.holds(text, complete) {
            self.whole = true;
        } else {
            self.unclear |= !complete || self.shares_line(text);
        }
    }

    /// Reads text that is not known to be a message of the reader's in this
    /// conversation, so that it can cast doubt and never settle anything.
    pub fn mention(&mut self, text: &str) {
        self.unclear |= self.holds(text, true) || self.shares_line(text);
    }

    /// Forgets what came before this point, which the prompt was held after.
    pub fn restart(&mut self) {
        *self = Self::new(self.prompt, self.attachments);
    }

    /// What this comes to. A prompt `anchored` to where it was held was sent
    /// if it shows up after that; without knowing where, a message reading
    /// the same may be an earlier one.
    pub fn delivery(&self, anchored: bool) -> Delivery {
        if self.whole && anchored {
            return Delivery::Sent;
        }
        // A provider may record a command, or a message of files alone, in
        // words of its own.
        let recorded_otherwise = self.attachments
            || self.prompt.is_empty()
            || self.prompt.trim_start().starts_with(['/', '!', '$', '@']);
        if self.doubtful() || self.inputs && recorded_otherwise {
            Delivery::Unclear
        } else {
            Delivery::NotSent
        }
    }

    /// What a history that can't be followed to its end comes to, where what
    /// was read of it is known to be `after` where the prompt was held.
    fn unfollowed(&self, after: bool) -> Delivery {
        if after && self.doubtful() {
            Delivery::Unclear
        } else {
            Delivery::Unknown
        }
    }

    fn doubtful(&self) -> bool {
        self.whole || self.unclear
    }

    fn holds(&self, text: &str, complete: bool) -> bool {
        !self.prompt.is_empty() && holds_lines(text, self.prompt, complete)
    }

    /// Whether any line of the prompt that says something is a line of
    /// `text`: part of what was held may have been sent on its own.
    fn shares_line(&self, text: &str) -> bool {
        let lines: HashSet<&str> = text.lines().map(str::trim).collect();
        self.prompt
            .lines()
            .map(str::trim)
            .any(|line| line.contains(char::is_alphanumeric) && lines.contains(line))
    }
}

/// Whether `provider` keeps a history here that can be read after `anchors`.
pub fn supports(provider: Provider, anchors: &[HeldPromptAnchor]) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex)
        && anchors.iter().all(|anchor| {
            anchor
                .last_user
                .as_deref()
                .is_none_or(|id| input_id(provider, id).is_some())
        })
}

/// Whether `prompt`, with files where `attachments` says so, was sent in
/// `session` after each of `anchors`. Without any, it is looked for in the
/// whole conversation, which can only show that it was never sent.
///
/// Reads only the exact launch's history. One that is missing, unreadable or
/// has a record this can't follow says nothing either way.
pub fn delivery(
    session: &Session,
    anchors: &[HeldPromptAnchor],
    prompt: &str,
    attachments: bool,
) -> Delivery {
    if !supports(session.launch.provider, anchors)
        || !anchors.iter().all(|anchor| anchor.matches_session(session))
    {
        return Delivery::Unknown;
    }
    let Some(id) = session.launch.session_id.as_deref() else {
        return Delivery::Unknown;
    };
    let Some((file, len)) = open_native_history(&session.launch) else {
        return Delivery::Unknown;
    };
    if len > HISTORY_LIMIT {
        return Delivery::Unknown;
    }
    let provider = session.launch.provider;
    let required = anchors
        .iter()
        .filter_map(|anchor| input_id(provider, anchor.last_user.as_deref()?))
        .collect();
    let history = BufReader::new(file.take(len));
    let evidence = Evidence::new(prompt, attachments);
    let anchored = !anchors.is_empty();
    match provider {
        Provider::Claude => claude(history, id, required, evidence, anchored),
        Provider::Codex => codex(history, id, required, evidence, anchored),
        _ => Delivery::Unknown,
    }
}

fn input_id(provider: Provider, id: &str) -> Option<&str> {
    let id = TranscriptPart::parse(id).map_or(id, |part| part.item);
    let (message, block) = match provider {
        Provider::Claude => id.rsplit_once(':')?,
        Provider::Codex => {
            let (input, block) = id.rsplit_once("/input/")?;
            let (turn, item) = input.split_once('/')?;
            uuid::Uuid::parse_str(turn).ok()?;
            if item.is_empty() {
                return None;
            }
            (input, block)
        }
        _ => return None,
    };
    block.parse::<usize>().ok()?;
    (!message.is_empty()).then_some(message)
}

fn records(mut history: impl BufRead, mut record: impl FnMut(Value)) -> bool {
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut history)
            .take(RECORD_LIMIT + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(0) => return true,
            Ok(_) if line.len() as u64 > RECORD_LIMIT => return false,
            Ok(_) if line.ends_with(b"\n") => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(value) = serde_json::from_slice(&line) else {
                    return false;
                };
                record(value);
            }
            // A partial record can change which messages the provider keeps.
            Ok(_) | Err(_) => return false,
        }
    }
}

fn codex(
    history: impl BufRead,
    id: &str,
    mut required: HashSet<&str>,
    mut evidence: Evidence<'_>,
    anchored: bool,
) -> Delivery {
    let mut headers = 0;
    let mut exact = false;
    let mut seen = HashSet::new();
    let read = records(history, |row| {
        let payload = &row["payload"];
        if row["type"] == "session_meta" {
            headers += 1;
            exact = headers == 1 && payload["id"].as_str() == Some(id);
            return;
        }
        // The same message is also kept as it went to the model, and older
        // releases kept no item for it.
        if row["type"] == "response_item" && payload["role"] == "user" {
            texts(&payload["content"]).for_each(|text| evidence.mention(text));
            return;
        }
        if row["type"] != "event_msg" {
            return;
        }
        if payload["type"] == "user_message" {
            texts(&payload["message"]).for_each(|text| evidence.mention(text));
            evidence.inputs = true;
            return;
        }
        if payload["type"] != "item_completed" || payload["item"]["type"] != "UserMessage" {
            return;
        }
        let content = &payload["item"]["content"];
        let (Some(turn), Some(item), true) = (
            payload["turn_id"].as_str(),
            payload["item"]["id"].as_str(),
            payload["thread_id"].as_str() == Some(id),
        ) else {
            texts(content).for_each(|text| evidence.mention(text));
            return;
        };
        let key = format!("{turn}/{item}");
        if !seen.insert(key.clone()) {
            return;
        }
        if required.remove(key.as_str()) {
            evidence.restart();
        } else {
            evidence.inputs = true;
            texts(content).for_each(|text| evidence.input(text, true));
        }
    });
    let after = exact && required.is_empty();
    if read && after {
        evidence.delivery(anchored)
    } else {
        evidence.unfollowed(after)
    }
}

struct ClaudeRecord {
    parent: Option<String>,
    input: Option<String>,
    matches: bool,
    conversation: bool,
    visible: bool,
}

/// Whether the selected branch shows the prompt after its anchors proves it
/// was sent. Anywhere else after them in the file, such as a branch gone back
/// on, it only casts doubt.
fn claude(
    history: impl BufRead,
    id: &str,
    mut required: HashSet<&str>,
    mut evidence: Evidence<'_>,
    anchored: bool,
) -> Delivery {
    let mut unread = required.clone();
    let mut chain = HashMap::new();
    let mut inputs = HashSet::new();
    let mut retracted = HashSet::new();
    let mut ambiguous = false;
    let mut head = None;
    if !records(history, |row| {
        if ambiguous {
            return;
        }
        if row["sessionId"]
            .as_str()
            .is_some_and(|session| session != id)
        {
            ambiguous = true;
            return;
        }
        for field in ["supersedes", "retracted_message_uuids"] {
            if let Some(ids) = row[field].as_array() {
                retracted.extend(ids.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
        let input = claude_input(&row, id);
        match input {
            Some((input, _)) if unread.remove(input) => evidence.restart(),
            Some((_, content)) => {
                evidence.inputs = true;
                texts(content).for_each(|text| evidence.input(text, true));
            }
            None => [
                &row["message"]["content"],
                &row["attachment"]["prompt"],
                &row["content"],
            ]
            .into_iter()
            .filter(|_| {
                matches!(
                    row["type"].as_str(),
                    Some("user" | "attachment" | "queue-operation")
                )
            })
            .flat_map(texts)
            .for_each(|text| evidence.mention(text)),
        }
        let Some(carrier) = row["uuid"].as_str() else {
            return;
        };
        let kind = row["type"].as_str();
        if !matches!(
            kind,
            Some("user" | "assistant" | "progress" | "system" | "attachment")
        ) {
            return;
        }
        let main = row["isSidechain"] != true && row["teamName"].as_str().is_none_or(str::is_empty);
        let conversation = matches!(kind, Some("user" | "assistant"));
        let parent = match row.get("parentUuid") {
            Some(parent) => parent.as_str().map(str::to_owned),
            None if conversation && main => chain.get(carrier).map_or_else(
                || head.clone(),
                |record: &ClaudeRecord| record.parent.clone(),
            ),
            None => None,
        };
        let matches =
            input.is_some_and(|(_, content)| texts(content).any(|text| evidence.holds(text, true)));
        let input = input.map(|(id, _)| id.to_owned());
        let visible = conversation
            && main
            && (row["isMeta"] != true || row["origin"]["kind"] == "peer")
            && row["repeatsCompactSummary"] != true;
        if let Some(previous) = chain.get(carrier) {
            ambiguous = previous.parent != parent
                || previous.input != input
                || previous.matches != matches
                || previous.visible != visible
                || previous.conversation != conversation
                || conversation && main && head.as_deref() != Some(carrier);
            return;
        }
        if chain.len() == CLAUDE_INDEX_LIMIT {
            ambiguous = true;
            return;
        }
        chain.insert(
            carrier.to_owned(),
            ClaudeRecord {
                parent,
                input: input.filter(|id| inputs.insert(id.clone())),
                matches,
                conversation,
                visible,
            },
        );
        if conversation && main {
            head = Some(carrier.to_owned());
        }
    }) || ambiguous
        || !unread.is_empty()
    {
        return evidence.unfollowed(unread.is_empty());
    }
    // Whatever the branch below doesn't prove, the file can still doubt.
    let otherwise = evidence.delivery(false);
    if !anchored {
        return otherwise;
    }
    // A hidden or retracted tip can make the transcript renderer select a
    // different leaf. Leave the saved input available when the branch is unclear.
    if !head.as_ref().is_some_and(|head| {
        !retracted.contains(head)
            && chain.get(head).is_some_and(|record| record.visible)
            && !has_later_claude_message(&chain, head)
    }) {
        return otherwise;
    }
    // Read only the selected branch. An earlier sibling can carry identical
    // words without having delivered the saved prompt in this conversation.
    let mut after_anchors = true;
    let mut found = false;
    while let Some(id) = head {
        let Some(record) = chain.remove(&id) else {
            break;
        };
        if let Some(input) = record.input.as_deref()
            && !retracted.contains(&id)
            && !retracted.contains(input)
        {
            if required.remove(input) {
                after_anchors = false;
            } else if after_anchors && record.matches {
                found = true;
            }
        }
        if required.is_empty() && (found || !after_anchors) {
            return if found { Delivery::Sent } else { otherwise };
        }
        head = record.parent;
    }
    otherwise
}

/// The message of the reader's that `row` records in the conversation `id`,
/// by the name it goes by there, with its content.
fn claude_input<'a>(row: &'a Value, id: &str) -> Option<(&'a str, &'a Value)> {
    let carrier = row["uuid"].as_str()?;
    if row["sessionId"].as_str() != Some(id) {
        return None;
    }
    // One taken into a running turn is kept only as the queue's attachment.
    if let Some(prompt) = crate::agent::claude::queued_prompt(row) {
        let source = row["attachment"]["source_uuid"].as_str();
        return Some((source.unwrap_or(carrier), prompt));
    }
    let message = &row["message"];
    (row["type"] == "user" && crate::agent::claude::root_input(row)).then(|| {
        (
            message["id"].as_str().unwrap_or(carrier),
            &message["content"],
        )
    })
}

fn has_later_claude_message(records: &HashMap<String, ClaudeRecord>, tip: &str) -> bool {
    let mut traversed = HashSet::new();
    records
        .values()
        .filter(|record| record.conversation)
        .any(|record| {
            let mut next = record.parent.as_deref();
            while let Some(parent) = next {
                if parent == tip {
                    return true;
                }
                if !traversed.insert(parent) {
                    break;
                }
                next = records
                    .get(parent)
                    .filter(|record| !record.conversation)
                    .and_then(|record| record.parent.as_deref());
            }
            false
        })
}

/// Each text a message's `content` holds.
fn texts(content: &Value) -> impl Iterator<Item = &str> {
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    content
        .as_str()
        .into_iter()
        .chain(blocks.iter().filter_map(|block| {
            matches!(block["type"].as_str(), Some("text" | "Text" | "input_text"))
                .then(|| block["text"].as_str())
                .flatten()
        }))
}

/// A restored batch can have been sent together with other complete lines.
pub fn holds_lines(message: &str, part: &str, whole: bool) -> bool {
    let message = message.trim_end();
    let starts = std::iter::once(0).chain(message.match_indices('\n').map(|(at, _)| at + 1));
    starts.into_iter().any(|at| {
        message[at..]
            .strip_prefix(part)
            .is_some_and(|rest| rest.starts_with('\n') || rest.is_empty() && whole)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const THREAD: &str = "a8ef1f75-77de-4ac2-bc8f-55ba7845b028";
    const TURN: &str = "a8ef1f75-77de-4ac2-bc8f-55ba7845b029";

    fn lines(rows: impl IntoIterator<Item = Value>) -> Vec<u8> {
        let mut history = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut history, &row).unwrap();
            history.push(b'\n');
        }
        history
    }

    fn codex_after(rows: impl IntoIterator<Item = Value>, prompt: &str) -> Delivery {
        let anchor = format!("{TURN}/anchor");
        let history = lines(
            [
                json!({"type":"session_meta","payload":{"id":THREAD}}),
                item(THREAD, "earlier", "held"),
                item(THREAD, "anchor", "held"),
            ]
            .into_iter()
            .chain(rows),
        );
        codex(
            history.as_slice(),
            THREAD,
            [anchor.as_str()].into(),
            Evidence::new(prompt, false),
            true,
        )
    }

    fn item(thread: &str, id: &str, text: &str) -> Value {
        json!({
            "type":"event_msg",
            "payload":{
                "type":"item_completed","thread_id":thread,"turn_id":TURN,
                "item":{"id":id,"type":"UserMessage","content":[{"type":"text","text":text}]},
            },
        })
    }

    fn claude_after(history: &[u8], prompt: &str) -> Delivery {
        claude(
            history,
            THREAD,
            HashSet::from(["anchor"]),
            Evidence::new(prompt, false),
            true,
        )
    }

    fn input(id: &str, parent: Option<&str>, text: &str) -> Value {
        json!({
            "type":"user","sessionId":THREAD,"uuid":id,"parentUuid":parent,
            "message":{"role":"user","content":text},
        })
    }

    #[test]
    fn codex_tells_a_later_message_of_the_exact_thread_from_none() {
        assert_eq!(codex_after([], "held"), Delivery::NotSent);
        assert_eq!(
            codex_after([item(THREAD, "later", "held\nmore")], "held"),
            Delivery::Sent
        );
        assert_eq!(
            codex_after([item(THREAD, "later", "something else")], "held"),
            Delivery::NotSent,
            "the conversation moved on without it"
        );
        assert_eq!(
            codex_after([item("other", "later", "held")], "held"),
            Delivery::Unclear,
            "another thread's copy settles nothing"
        );
        assert_eq!(
            codex_after([item(THREAD, "later", "first")], "first\nsecond"),
            Delivery::Unclear,
            "part of it was sent"
        );
        assert_eq!(
            codex_after([item(THREAD, "later", "reworded")], "/review the branch"),
            Delivery::Unclear,
            "a command may be kept in other words"
        );
        let model = json!({"type":"response_item","payload":{
            "type":"message","role":"user","content":[{"type":"input_text","text":"held"}],
        }});
        assert_eq!(
            codex_after([model], "held"),
            Delivery::Unclear,
            "it reached the model without its own item"
        );
    }

    #[test]
    fn a_history_that_cannot_be_followed_settles_nothing() {
        let anchor = format!("{TURN}/anchor");
        let read = |history: &[u8]| {
            codex(
                history,
                THREAD,
                [anchor.as_str()].into(),
                Evidence::new("held", false),
                true,
            )
        };
        let header = json!({"type":"session_meta","payload":{"id":THREAD}});
        assert_eq!(read(b""), Delivery::Unknown);
        assert_eq!(
            read(&lines([header.clone()])),
            Delivery::Unknown,
            "the message it was held after is missing"
        );
        let mut torn = lines([header, item(THREAD, "anchor", "start")]);
        assert_eq!(read(&torn), Delivery::NotSent);
        torn.extend(b"{\"type\":\"event_msg\"");
        assert_eq!(read(&torn), Delivery::Unknown);
        let mut doubtful = lines([
            json!({"type":"session_meta","payload":{"id":THREAD}}),
            item(THREAD, "anchor", "start"),
            item("other", "later", "held"),
        ]);
        doubtful.extend(b"{\"type\":\"event_msg\"");
        assert_eq!(
            read(&doubtful),
            Delivery::Unclear,
            "what could be read may be the prompt"
        );
    }

    #[test]
    fn a_prompt_without_its_place_can_only_be_shown_unsent() {
        let history = lines([
            json!({"type":"session_meta","payload":{"id":THREAD}}),
            item(THREAD, "first", "held"),
        ]);
        let read = |prompt: &str, attachments: bool| {
            codex(
                history.as_slice(),
                THREAD,
                HashSet::new(),
                Evidence::new(prompt, attachments),
                false,
            )
        };
        assert_eq!(read("held", false), Delivery::Unclear);
        assert_eq!(read("never sent", false), Delivery::NotSent);
        assert_eq!(read("never sent", true), Delivery::Unclear);
        assert_eq!(read("", true), Delivery::Unclear);
    }

    #[test]
    fn claude_keeps_a_message_taken_into_a_running_turn_as_the_readers() {
        let taken = |prompt: &str, kind: &str| {
            json!({
                "type":"attachment","sessionId":THREAD,"uuid":"taken","parentUuid":"anchor",
                "attachment":{
                    "type":"queued_command","commandMode":"prompt","source_uuid":"sent",
                    "origin":{"kind":kind},"prompt":prompt,
                },
            })
        };
        let reply = json!({
            "type":"assistant","sessionId":THREAD,"uuid":"reply","parentUuid":"taken",
            "message":{"role":"assistant","content":"Done."},
        });
        let after = |row: Value| {
            claude_after(
                &lines([input("anchor", None, "start"), row, reply.clone()]),
                "held",
            )
        };
        assert_eq!(after(taken("held", "human")), Delivery::Sent);
        assert_eq!(after(taken("held", "peer")), Delivery::Unclear);
        let waiting = json!({
            "type":"queue-operation","operation":"enqueue","sessionId":THREAD,"content":"held",
        });
        assert_eq!(
            claude_after(&lines([input("anchor", None, "start"), waiting]), "held"),
            Delivery::Unclear,
            "it was queued, and the history doesn't say it was read"
        );
        assert_eq!(
            claude_after(&lines([input("anchor", None, "held")]), "held"),
            Delivery::NotSent
        );
    }

    #[test]
    fn claude_skips_a_sibling_replay_and_can_find_a_prompt_far_behind_the_tip() {
        let start = [
            input("first", None, "held"),
            input("anchor", Some("first"), "held"),
            input("sibling", Some("anchor"), "held"),
            input("branch", Some("anchor"), "another prompt"),
        ];
        let sibling = lines(start.clone());
        assert_eq!(claude_after(&sibling, "held"), Delivery::Unclear);
        let mut meta = input("meta", Some("sibling"), "injected");
        meta["isMeta"] = json!(true);
        let hidden_tip = lines(start.clone().into_iter().chain([meta]));
        assert_eq!(claude_after(&hidden_tip, "held"), Delivery::Unclear);
        let mut child = input("child", Some("sent"), "side conversation");
        child["isSidechain"] = json!(true);
        let hidden_child = lines(
            start
                .clone()
                .into_iter()
                .chain([input("sent", Some("anchor"), "held"), child]),
        );
        assert_eq!(claude_after(&hidden_child, "held"), Delivery::Unclear);
        let rewritten = lines(start.clone().into_iter().chain([
            input("sent", Some("branch"), "held"),
            input("confirmed", Some("sent"), "unrelated"),
            input("sent", Some("branch"), "revised"),
        ]));
        assert_eq!(claude_after(&rewritten, "held"), Delivery::Unclear);
        let mut history = lines(
            start
                .into_iter()
                .chain([input("sent", Some("branch"), "held")]),
        );
        let mut parent = "sent".to_owned();
        for number in 0..160 {
            let id = format!("assistant-{number}");
            history.extend(lines([json!({
                "type":"assistant","sessionId":THREAD,"uuid":id,"parentUuid":parent,
                "message":{"role":"assistant","content":"output"},
            })]));
            parent = id;
        }
        assert_eq!(claude_after(&history, "held"), Delivery::Sent);
    }
}
