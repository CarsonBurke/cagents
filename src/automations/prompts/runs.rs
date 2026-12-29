//! What each run of an automation that answers prompts was asked, and what
//! came of it, as its own chat shows it in place of the text it was sent.
//!
//! The daemon keeps what a run was asked as it starts, so a run that is still
//! deciding, failed or was passed over says so too. A chat finds a run's
//! message by [`sent_digest`] of the whole text, never by its wording, which
//! changes between versions and holds words that others wrote.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Decision, PromptContext};
use crate::{
    chat::{self, request_summary::AskForm},
    model::{AgentId, TerminalId},
};

/// The most kept of what one prompt asked. The message the run was sent, a
/// press away, has the rest.
const MAX_TEXT_BYTES: usize = 8 * 1024;
/// The most kept of a chat's title or a project's name.
const MAX_NAME_BYTES: usize = 200;
/// How much of a message [`sent_digest`] reads: less than the first part of a
/// message too long for a transcript to show in one.
const DIGESTED_BYTES: usize = 32 * 1024;

/// One prompt a run was asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub session: TerminalId,
    pub request_id: String,
    pub form: AskForm,
    /// What it asked for, in its own lines, without credentials.
    pub text: String,
    /// What else it asked for that `text` doesn't say, in brackets.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub besides: String,
    /// Whether `text` is only the start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut: bool,
    /// The project its chat worked in, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// What its chat was called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    /// The device its chat was on, where that is another one than the
    /// automation's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

impl Asked {
    /// What `context` asks, in `session` of the project called `project`.
    pub fn of(session: TerminalId, context: &PromptContext, project: Option<&str>) -> Self {
        let ask = context.request.whole_ask(MAX_TEXT_BYTES);
        Self {
            session,
            request_id: context.request.id.clone(),
            form: ask.form,
            text: ask.text,
            besides: ask.besides,
            cut: ask.cut,
            project: project.and_then(name),
            chat: context.title.as_deref().and_then(name),
            device: context.device.as_deref().and_then(name),
        }
    }

    /// What a decision from before runs kept this says was asked.
    pub fn recorded_in(decision: &Decision) -> Self {
        Self {
            session: decision.session,
            request_id: decision.request_id.clone(),
            form: AskForm::Other,
            text: decision.asked().to_owned(),
            besides: String::new(),
            cut: false,
            project: None,
            chat: None,
            device: decision.device.clone(),
        }
    }
}

/// `text` on a line, or `None` for one that says nothing.
fn name(text: &str) -> Option<String> {
    let mut name = super::one_line(text);
    crate::agent_execution::truncate(&mut name, MAX_NAME_BYTES);
    (!name.is_empty()).then_some(name)
}

/// What the daemon keeps of a run as it starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub prompts: Vec<Asked>,
    /// [`sent_digest`] of the text its agent was sent, where that was known
    /// by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
}

/// One prompt of a run, and what came of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    pub asked: Asked,
    pub stand: Stand,
    /// Whether it still waits in its session for the person, to whom it was
    /// left. Unknown, and so false, for one on another device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waits: bool,
}

/// How a prompt a run was asked about stands, by what the daemon did rather
/// than by what the run replied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stand {
    /// The run is deciding it, or its answer is on its way.
    Deciding,
    Decided(Box<Decision>),
    /// The run ended without an answer, for this reason, and another decides
    /// it.
    Failed(String),
    /// The run answered, but its answer wasn't given, since the chat had gone
    /// on; another run decides it.
    PassedOver,
    /// The run ended, and no decision of it was recorded.
    Unknown,
    /// The run ended, and decisions as old as it are no longer kept.
    Forgotten,
}

/// A run and the prompts it was asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptRun {
    pub firing: Uuid,
    pub at_ms: u64,
    /// [`sent_digest`] of the text its agent was sent, once it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
    /// What tells `prompts` from what they were before anything about them
    /// changed.
    #[serde(default)]
    pub mark: String,
    pub prompts: Vec<Prompt>,
}

impl PromptRun {
    pub fn deciding(&self) -> bool {
        self.prompts
            .iter()
            .any(|prompt| prompt.stand == Stand::Deciding)
    }

    /// Whether one of its prompts still waits for the person.
    pub fn waits(&self) -> bool {
        self.prompts.iter().any(|prompt| prompt.waits)
    }

    pub fn place(&self) -> Place {
        Place {
            at_ms: self.at_ms,
            firing: self.firing,
        }
    }
}

/// Where a run stands among an agent's, which are in the order they began.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Place {
    pub at_ms: u64,
    pub firing: Uuid,
}

/// A run a reader has, as it had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub firing: Uuid,
    /// Its [`PromptRun::mark`].
    pub mark: String,
}

/// Asks for the runs of an agent, the newest first where they are more than
/// one [`Page`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub agent: AgentId,
    /// Leaves out runs from before this, but for those `held`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Leaves out this run and those after it: the [`Page::older`] of the
    /// page before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Place>,
    /// Runs to read again, each left out where nothing about it changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<Held>,
}

impl Request {
    pub fn all(agent: AgentId) -> Self {
        Self {
            agent,
            since_ms: None,
            before: None,
            held: Vec::new(),
        }
    }
}

/// The runs a [`Request`] asked for, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub runs: Vec<PromptRun>,
    /// Where the next page goes on, while there may be older ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<Place>,
}

/// What tells the message a run was sent from any other in its chat. Two runs
/// sent the same text share it, and are told apart by their order.
pub fn sent_digest(text: &str) -> String {
    let text = text.trim();
    crate::digest::sha256_hex(&text[..text.floor_char_boundary(DIGESTED_BYTES)])
}

/// Whether `item` can be a message a run was sent, whose digest is worth
/// making: a message with words, and not the later part of one.
pub fn may_be_sent(item: &chat::Item) -> Option<&str> {
    match &item.content {
        chat::ItemContent::Text {
            text,
            thinking: false,
            ..
        } if item.role == chat::Role::User && chat::TranscriptPart::parse(&item.id).is_none() => {
            Some(text)
        }
        _ => None,
    }
}
