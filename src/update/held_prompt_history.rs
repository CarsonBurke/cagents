//! Positive delivery evidence in a provider's own saved conversation.
use super::resume_point::open_native_history;
use crate::{
    agent::Provider,
    chat::{Session, TranscriptPart},
    model::HeldPromptAnchor,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read},
};

const HISTORY_LIMIT: u64 = 256 * 1024 * 1024;
const RECORD_LIMIT: u64 = 8 * 1024 * 1024;
const CLAUDE_INDEX_LIMIT: usize = 200_000;

pub fn supports(provider: Provider, anchors: &[HeldPromptAnchor]) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex)
        && anchors.iter().all(|anchor| {
            anchor
                .last_user
                .as_deref()
                .is_none_or(|id| input_id(provider, id).is_some())
        })
}

/// Use only the exact launch's history. An unreadable or unrecognized record
/// cannot be used as evidence to discard saved input.
pub fn delivered(session: &Session, anchors: &[HeldPromptAnchor], prompt: &str) -> bool {
    if prompt.is_empty()
        || !supports(session.launch.provider, anchors)
        || !anchors.iter().all(|anchor| anchor.matches_session(session))
    {
        return false;
    }
    let Some(id) = session.launch.session_id.as_deref() else {
        return false;
    };
    let Some((file, len)) = open_native_history(&session.launch) else {
        return false;
    };
    if len > HISTORY_LIMIT {
        return false;
    }
    let provider = session.launch.provider;
    let required = anchors
        .iter()
        .filter_map(|anchor| input_id(provider, anchor.last_user.as_deref()?))
        .collect();
    let history = BufReader::new(file.take(len));
    match provider {
        Provider::Claude => claude(history, id, required, prompt),
        Provider::Codex => codex(history, id, required, prompt),
        _ => false,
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

fn codex(history: impl BufRead, id: &str, mut required: HashSet<&str>, prompt: &str) -> bool {
    let mut headers = 0;
    let mut exact = false;
    let mut delivered = false;
    let mut seen = HashSet::new();
    records(history, |row| {
        let payload = &row["payload"];
        if row["type"] == "session_meta" {
            headers += 1;
            exact = headers == 1 && payload["id"].as_str() == Some(id);
            return;
        }
        if !exact
            || row["type"] != "event_msg"
            || payload["type"] != "item_completed"
            || payload["thread_id"].as_str() != Some(id)
            || payload["item"]["type"] != "UserMessage"
        {
            return;
        }
        let (Some(turn), Some(item)) =
            (payload["turn_id"].as_str(), payload["item"]["id"].as_str())
        else {
            return;
        };
        let key = format!("{turn}/{item}");
        if !seen.insert(key.clone()) {
            return;
        }
        if required.is_empty() && text_matches(&payload["item"]["content"], prompt) {
            delivered = true;
        }
        required.remove(key.as_str());
    }) && exact
        && delivered
}

struct ClaudeRecord {
    parent: Option<String>,
    input: Option<String>,
    matches: bool,
    conversation: bool,
    visible: bool,
}

fn claude(history: impl BufRead, id: &str, mut required: HashSet<&str>, prompt: &str) -> bool {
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
        let message = &row["message"];
        let input = (row["type"] == "user"
            && row["sessionId"].as_str() == Some(id)
            && crate::agent::claude::root_input(&row))
        .then(|| message["id"].as_str().unwrap_or(carrier).to_owned());
        let matches = input.is_some() && text_matches(&message["content"], prompt);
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
    {
        return false;
    }
    // A hidden or retracted tip can make the transcript renderer select a
    // different leaf. Leave the saved input available when the branch is unclear.
    if !head.as_ref().is_some_and(|head| {
        !retracted.contains(head)
            && chain.get(head).is_some_and(|record| record.visible)
            && !has_later_claude_message(&chain, head)
    }) {
        return false;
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
            return found;
        }
        head = record.parent;
    }
    false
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

fn text_matches(content: &Value, prompt: &str) -> bool {
    if let Some(text) = content.as_str() {
        return holds_lines(text, prompt, true);
    }
    content.as_array().is_some_and(|blocks| {
        blocks.iter().any(|block| {
            matches!(block["type"].as_str(), Some("text" | "Text"))
                && block["text"]
                    .as_str()
                    .is_some_and(|text| holds_lines(text, prompt, true))
        })
    })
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

    #[test]
    fn codex_matches_only_a_later_user_item_of_the_exact_thread() {
        let header = json!({"type":"session_meta","payload":{"id":THREAD}});
        let item = |thread: &str, id: &str, text: &str| {
            json!({
                "type":"event_msg",
                "payload":{
                    "type":"item_completed","thread_id":thread,"turn_id":TURN,
                    "item":{"id":id,"type":"UserMessage","content":[{"type":"text","text":text}]},
                },
            })
        };
        let start = [
            header,
            item(THREAD, "earlier", "held"),
            item(THREAD, "anchor", "held"),
        ];
        let key = format!("{TURN}/anchor");
        let earlier = lines(
            start
                .clone()
                .into_iter()
                .chain([item("other", "later", "held")]),
        );
        assert!(!codex(
            earlier.as_slice(),
            THREAD,
            [key.as_str()].into(),
            "held"
        ));
        let later = lines(
            start
                .into_iter()
                .chain([item(THREAD, "later", "held\nmore")]),
        );
        assert!(codex(
            later.as_slice(),
            THREAD,
            [key.as_str()].into(),
            "held"
        ));
    }

    #[test]
    fn claude_skips_a_sibling_replay_and_can_find_a_prompt_far_behind_the_tip() {
        let input = |id: &str, parent: Option<&str>, text: &str| {
            json!({
                "type":"user","sessionId":THREAD,"uuid":id,"parentUuid":parent,
                "message":{"role":"user","content":text},
            })
        };
        let start = [
            input("first", None, "held"),
            input("anchor", Some("first"), "held"),
            input("sibling", Some("anchor"), "held"),
            input("branch", Some("anchor"), "another prompt"),
        ];
        let required = HashSet::from(["anchor"]);
        let sibling = lines(start.clone());
        assert!(!claude(
            sibling.as_slice(),
            THREAD,
            required.clone(),
            "held"
        ));
        let mut meta = input("meta", Some("sibling"), "injected");
        meta["isMeta"] = json!(true);
        let hidden_tip = lines(start.clone().into_iter().chain([meta]));
        assert!(!claude(
            hidden_tip.as_slice(),
            THREAD,
            required.clone(),
            "held"
        ));
        let mut child = input("child", Some("sent"), "side conversation");
        child["isSidechain"] = json!(true);
        let hidden_child = lines(
            start
                .clone()
                .into_iter()
                .chain([input("sent", Some("anchor"), "held"), child]),
        );
        assert!(!claude(
            hidden_child.as_slice(),
            THREAD,
            required.clone(),
            "held"
        ));
        let rewritten = lines(start.clone().into_iter().chain([
            input("sent", Some("branch"), "held"),
            input("confirmed", Some("sent"), "unrelated"),
            input("sent", Some("branch"), "revised"),
        ]));
        assert!(!claude(
            rewritten.as_slice(),
            THREAD,
            required.clone(),
            "held"
        ));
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
        assert!(claude(history.as_slice(), THREAD, required, "held"));
    }
}
