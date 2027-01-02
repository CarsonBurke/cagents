//! Claude Code titles a conversation only in its own terminal window, so a
//! chat here would go on being called by the first words typed. Once its first
//! turn has ended cagents asks for that title, with the control request the
//! Agent SDK has for it: `generate_session_title`.
//!
//! Claude Code sends the request below to its small model, with no tools and
//! beside whatever else goes on. With `persist` it gives a title the
//! conversation already has instead, and saves a new one in the transcript as
//! its terminal window does, so it is made once wherever the chat is opened.
use super::*;

/// The first Claude Code release the request was seen in. An older one answers
/// with an error, which says nothing to anyone.
const TITLES_SINCE: semver::Version = semver::Version::new(2, 1, 74);

pub(super) const REQUEST: &str = "generate_session_title";

/// What a title is made from: the start of what was asked and of the answer.
const REQUEST_BYTES: usize = 2_000;
const ANSWER_BYTES: usize = 1_000;

#[derive(Default)]
pub(super) struct Naming {
    /// The CLI answers the request; see [`TITLES_SINCE`].
    offered: bool,
    /// Somebody named the chat, or it goes by its bot's or command's name.
    pub(super) named: bool,
    /// A title was asked of this process for this conversation, whatever
    /// came of it.
    asked: bool,
    /// The start of the first message that [`begins_work`].
    request: Option<String>,
}

impl Naming {
    pub(super) fn connected(&mut self, version: &str) {
        self.offered = semver::Version::parse(version).is_ok_and(|version| version >= TITLES_SINCE);
    }

    pub(super) fn observe(&mut self, text: &str) {
        if self.request.is_some() {
            return;
        }
        let words = crate::agent_execution::mailbox::naming_words(text).trim();
        // A command of Claude Code's own, such as `/model`, asks for nothing.
        if !words.starts_with('/') && begins_work(words) {
            self.request = Some(start(words, REQUEST_BYTES).to_owned());
        }
    }

    /// The process that was asked ends before it answered.
    pub(super) fn unanswered(&mut self) {
        self.asked = false;
    }

    /// The conversation was cleared. What the chat was named stays.
    pub(super) fn reset(&mut self) {
        self.asked = false;
        self.request = None;
    }
}

/// Whether `words` ask for something, rather than greet. An agent told only who
/// it is or what to read was asked for what its answer is about.
fn begins_work(words: &str) -> bool {
    use crate::workspace_model::{channel_title_from_prompt, names_nothing, request_title};
    channel_title_from_prompt(words).is_some()
        || request_title(words).is_some_and(|title| names_nothing(&title))
}

fn start(text: &str, bytes: usize) -> &str {
    &text[..text.floor_char_boundary(bytes)]
}

pub(super) fn is_title_request(request: &Value) -> bool {
    request["subtype"] == REQUEST
}

impl Claude {
    /// Asks for the conversation's title as a turn that ended with `answer`
    /// ends, unless it has one or was asked for it. Nothing waits for it, and
    /// where it can't be had the chat keeps the name it shows.
    pub(super) fn ask_title(&mut self, answer: &str, step: &mut Step) {
        if !self.naming.offered
            || self.naming.named
            || self.naming.asked
            || self.titles.as_ref().is_some_and(|titles| titles.titled())
        {
            return;
        }
        let (Some(session), Some(request)) = (&self.session_id, &self.naming.request) else {
            return;
        };
        let description = format!("{request}\n\n{}", start(answer.trim(), ANSWER_BYTES));
        let request = json!({
            "subtype": REQUEST,
            "description": description.trim_end(),
            "persist": true,
            "_cagents_automatic": true,
            "_cagents_session": session,
        });
        if let Ok(asked) = self.control(request) {
            self.naming.asked = true;
            step.writes.extend(asked.writes);
        }
    }

    /// The title Claude Code answered `request` with, unless the conversation
    /// it was asked for was cleared since.
    pub(super) fn title_answered(&self, request: &Value, answer: &Value, step: &mut Step) {
        let session = string(request, "_cagents_session");
        if self.session_id.as_deref() != Some(session) {
            return;
        }
        if let Some(title) = answer["title"]
            .as_str()
            .and_then(crate::workspace_model::channel_title)
        {
            step.events.push(Event::Session {
                id: session.into(),
                title: Some(title),
            });
        }
    }
}
