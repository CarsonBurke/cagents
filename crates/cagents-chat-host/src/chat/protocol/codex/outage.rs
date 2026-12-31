//! The row that says Codex lost the model's stream and is trying again.
//!
//! Codex announces each attempt in an `error` notification of its own, worded
//! `Reconnecting... 2/5`, with what went wrong in `additionalDetails`. The
//! attempts of one outage are one piece of news, so they share a row, which
//! says the latest of them, and how it ended.
use super::*;
use crate::chat::DeliveryKind;

/// How Codex begins the message of an attempt.
const RECONNECTING: &str = "Reconnecting... ";
/// How much of a message's first line its row shows.
const HEADING_BYTES: usize = 160;

/// The outage whose row the next attempt may belong to.
pub(super) struct Outage {
    turn: String,
    /// The row's item ID.
    id: String,
    /// The last attempt Codex numbered.
    attempt: Option<u64>,
    /// The model has sent something since the last attempt.
    answered: bool,
    /// What the row says beneath its heading, while that says Codex is still
    /// reconnecting.
    reconnecting: Option<String>,
}

impl Outage {
    /// Codex counts the attempts of one request to the model, so a higher
    /// number than the last carries that count on even if part of an answer
    /// arrived between them. A count that starts over after one is news.
    fn continues(&self, turn: &str, attempt: Option<u64>) -> bool {
        self.turn == turn
            && (!self.answered
                || attempt
                    .zip(self.attempt)
                    .is_some_and(|(next, last)| next > last))
    }

    /// The row once it no longer says Codex is reconnecting, if it did.
    fn ended(&mut self, summary: &str) -> Option<Event> {
        let body = self.reconnecting.take()?;
        Some(row(self.id.clone(), summary.into(), body))
    }
}

impl Codex {
    /// The row for the attempt an `error` notification with `willRetry` tells
    /// of, whose text is `message`.
    pub(super) fn retry_notice(&mut self, message: &str, params: &Value) -> Event {
        let turn = params["turnId"].as_str().unwrap_or_default();
        let attempt = attempt(message);
        let (id, last) = match self.outage.take() {
            Some(outage) if outage.continues(turn, attempt) => (outage.id, outage.attempt),
            _ => (
                format!("{}{}", chat::CODEX_RETRY_PREFIX, uuid::Uuid::new_v4()),
                None,
            ),
        };
        let (summary, rest) = headed(message);
        let cause = params["error"]["additionalDetails"]
            .as_str()
            .unwrap_or_default()
            .trim();
        let body = match (rest, cause) {
            ("", cause) => cause.to_owned(),
            (rest, "") => rest.to_owned(),
            (rest, cause) => format!("{rest}\n\n{cause}"),
        };
        self.outage = Some(Outage {
            turn: turn.into(),
            id: id.clone(),
            attempt: attempt.or(last),
            answered: false,
            reconnecting: summary.starts_with(RECONNECTING).then(|| body.clone()),
        });
        row(id, summary, body)
    }

    /// The model sent something in the turn `params` names.
    pub(super) fn model_answered(&mut self, params: &Value, step: &mut Step) {
        if let Some(outage) = &mut self.outage
            && params["turnId"] == outage.turn.as_str()
        {
            outage.answered = true;
            step.events.extend(outage.ended("Reconnected"));
        }
    }

    /// `turn` failed, and what it failed on says why, so the row that was
    /// still waiting for the model would only say it a second time.
    pub(super) fn outage_failed(&mut self, turn: &str, step: &mut Step) {
        if let Some(outage) = self.outage.take_if(|outage| outage.turn == turn)
            && outage.reconnecting.is_some()
        {
            step.events.push(Event::ItemsRemoved {
                ids: vec![outage.id],
            });
        }
    }

    /// `turn` ended, or with none the whole thread did, so nothing in it is
    /// reconnecting any more, and the model didn't answer.
    pub(super) fn outage_unanswered(&mut self, turn: Option<&str>, step: &mut Step) {
        if let Some(mut outage) = self
            .outage
            .take_if(|outage| turn.is_none_or(|turn| outage.turn == turn))
        {
            step.events.extend(outage.ended("Lost the connection"));
        }
    }
}

/// Whether the model's stream starts `item`. Codex starts others by itself
/// while the connection is down, such as a subagent's news in its parent's
/// turn, and a command the person ran.
pub(super) fn from_model(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("commandExecution") => item["source"] != "userShell",
        Some(
            "agentMessage"
            | "reasoning"
            | "plan"
            | "fileChange"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "collabAgentToolCall"
            | "webSearch"
            | "imageGeneration",
        ) => true,
        _ => false,
    }
}

/// An outage's row. Codex goes on working, so it is advice, without the
/// provenance of an error that ended something.
fn row(id: String, summary: String, body: String) -> Event {
    Event::Item(Item {
        id,
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary,
            body,
        },
        started_at: None,
        at: None,
    })
}

/// Which attempt `Reconnecting... 2/5` is. A wait for the network has none.
fn attempt(message: &str) -> Option<u64> {
    let (attempt, _) = message.strip_prefix(RECONNECTING)?.split_once('/')?;
    attempt.parse().ok()
}

/// `message` as a row's heading and what goes beneath it. A first line too
/// long for a row is kept whole beneath its start.
fn headed(message: &str) -> (String, &str) {
    let message = message.trim();
    let (first, rest) = message
        .split_once(['\r', '\n'])
        .map_or((message, ""), |(first, rest)| (first, rest.trim_start()));
    if first.len() > HEADING_BYTES {
        let start = &first[..first.floor_char_boundary(HEADING_BYTES)];
        (format!("{start}…"), message)
    } else {
        (first.to_owned(), rest)
    }
}
