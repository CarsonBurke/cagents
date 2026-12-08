//! A pending request in one line, for a list that says what each waiting
//! session asks without opening it: the question, the tool and what it acts
//! on, or the plan's first line.
//!
//! Providers describe a request in their own shapes, so this reads the
//! request as the conversation shows it: Claude puts a question in its
//! field's label and Codex in the field's description; Claude ends an
//! approval's description with its command or its arguments in a fenced
//! block, after the paths an edit touches. Only the start of a long
//! description is read.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{PlainAnswer, QuickAnswer, Request, RequestKind};
use crate::notifications::presentation;

/// The longest summary, in characters.
pub const SUMMARY_CHARS: usize = 160;
/// How much of a description is read: an edit's description goes on with
/// the whole diff, which a summary does not need.
const SCANNED_BYTES: usize = 8 * 1024;

/// What a pending request asks, in a line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSummary {
    pub kind: RequestKind,
    /// Plain text without line breaks or control characters, at most
    /// [`SUMMARY_CHARS`] characters, cut with an ellipsis.
    pub summary: String,
    /// The request's ID in its conversation.
    ///
    /// This and the next two fields stay in the daemon: a session listing
    /// sends only the line, and a client that answers requests reads them
    /// with [`crate::terminal::ipc::named::ChatPendingRequests`].
    #[serde(skip)]
    pub id: String,
    /// [`Request::token`]: names exactly the request summarized, for an
    /// answer given from outside the conversation.
    #[serde(skip)]
    pub token: String,
    /// The answers that can be given from the summary alone, when it shows
    /// the whole request; see [`Request::quick_answers`].
    #[serde(skip)]
    pub quick: Vec<QuickAnswer>,
}

impl Request {
    /// This request in a line, with paths inside `directory`, the session's
    /// own, named relative to it. `None` when the request says nothing a
    /// line could carry. Its actions are read by their IDs; see
    /// [`Self::summary_read_by`].
    pub fn summary(&self, directory: Option<&Path>) -> Option<RequestSummary> {
        self.summary_read_by(directory, |action| self.plain_answer_by_id(action))
    }

    /// The first line of what [`Self::summary`] reads, at most
    /// [`SUMMARY_CHARS`] characters and cut with an ellipsis: what a record
    /// of the request keeps. A longer command's later lines are left out,
    /// since a record outlasts the conversation and they may hold what it
    /// should not keep. Empty when the request says nothing a line can carry.
    pub fn headline(&self) -> String {
        let text = self.reading(None).text;
        let text = if text.is_empty() {
            fallback(self)
        } else {
            text
        };
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let first = lines.next().unwrap_or_default();
        let ending = if lines.next().is_some() { "…" } else { "" };
        presentation::line_ending_with(first, ending, SUMMARY_CHARS)
    }

    fn reading(&self, directory: Option<&Path>) -> Read {
        match self.kind {
            RequestKind::Question => question(self),
            RequestKind::Approval => approval(self, directory),
            RequestKind::Plan => Read::part(first_line(scanned(&self.description)), 0),
            RequestKind::Consent => Read::part(String::new(), 0),
        }
    }

    /// [`Self::summary`], offering one-tap answers as `read`, the provider's
    /// plain reading of each action by ID, reads them.
    pub fn summary_read_by(
        &self,
        directory: Option<&Path>,
        read: impl Fn(&str) -> Option<PlainAnswer>,
    ) -> Option<RequestSummary> {
        let Read { text, more, whole } = self.reading(directory);
        let (text, whole) = if text.is_empty() {
            (fallback(self), false)
        } else {
            (text, whole)
        };
        let ending = if more > 0 {
            format!("(+{more} more)")
        } else {
            String::new()
        };
        let summary = presentation::line_ending_with(&text, &ending, SUMMARY_CHARS);
        // The line shows the whole request only when nothing was cut from
        // it or left for another line.
        let whole = whole
            && more == 0
            && self.description.len() <= SCANNED_BYTES
            && self.shows_plainly()
            && presentation::line(&text, SUMMARY_CHARS * 64) == summary;
        (!summary.is_empty() && !text.is_empty()).then(|| RequestSummary {
            kind: self.kind,
            summary,
            id: self.id.clone(),
            token: self.token(),
            quick: self.quick_answers(whole, read),
        })
    }

    /// Whether nothing in the request is hidden when shown as text: no
    /// control character but a line break or tab, no terminal escape and
    /// no invisible character, any of which a line drops while the provider
    /// still acts on it.
    fn shows_plainly(&self) -> bool {
        let fields = self.fields.iter().flat_map(|field| {
            [&field.id, &field.label, &field.description, &field.initial]
                .into_iter()
                .chain(
                    field
                        .choices
                        .iter()
                        .flat_map(|choice| [&choice.id, &choice.label, &choice.description]),
                )
        });
        let actions = self
            .actions
            .iter()
            .flat_map(|action| [&action.id, &action.label, &action.description]);
        [&self.id, &self.title, &self.description]
            .into_iter()
            .chain(fields)
            .chain(actions)
            .all(|text| !text.chars().any(presentation::hides))
    }
}

/// What a summary reads from a request: its line, how many more things of
/// the same kind it holds, and whether the line says all a person would
/// need to read to answer it.
struct Read {
    text: String,
    more: usize,
    whole: bool,
}

impl Read {
    fn part(text: String, more: usize) -> Self {
        Self {
            text,
            more,
            whole: false,
        }
    }

    fn whole(text: String) -> Self {
        Self {
            text,
            more: 0,
            whole: true,
        }
    }
}

/// What a provider says beside questions it asks in its fields, which tells
/// nothing more than that it waits.
pub const QUESTION_WAITING: [&str; 3] = [
    CLAUDE_QUESTION_WAITING,
    CODEX_QUESTION_WAITING,
    CODEX_OPTIONAL_QUESTION,
];
/// Claude's message beside the questions it asks.
pub const CLAUDE_QUESTION_WAITING: &str = "Claude is waiting for your answers.";
/// Codex's message beside a question it waits on.
pub const CODEX_QUESTION_WAITING: &str = "Codex is waiting for your answer.";
/// Codex's message beside a question it goes on working through.
pub const CODEX_OPTIONAL_QUESTION: &str = "Optional question; Codex can continue while you answer.";

/// The first question, and how many more the request asks. A question read
/// from its field's label or description is whole when the other only
/// names it and the request's message only says that it waits.
fn question(request: &Request) -> Read {
    // Some providers ask in the request's message and repeat its heading as
    // each field's label (Oh My Pi); the fields then hold input help.
    let message_first = request
        .fields
        .iter()
        .all(|field| field.label.is_empty() || field.label == request.title);
    if message_first {
        let message = prose(scanned(&request.description));
        // A form whose fields have only titles keeps its question there,
        // and some providers send no message beside it.
        if !message.is_empty() || request.fields.is_empty() {
            return Read::whole(message);
        }
    }
    let asked = request.fields.iter().find_map(|field| {
        let [label, description] = [field.label.trim(), field.description.trim()];
        // Claude asks in the label under a short header in the description;
        // Codex the other way round.
        let question = if description.ends_with('?') && !label.ends_with('?') {
            description
        } else if label.ends_with('?') || label.len() >= description.len() {
            label
        } else {
            description
        };
        // The header beside the question only names it.
        let other = if question == label {
            description
        } else {
            label
        };
        let whole = other.chars().count() <= QUESTION_HEADER_CHARS
            && !other.contains('\n')
            && waits_only(&request.description);
        (!question.is_empty()).then(|| (prose(scanned(question)), whole))
    });
    match asked {
        Some((asked, whole)) => Read {
            whole,
            ..Read::part(asked, request.fields.len() - 1)
        },
        None => Read::part(String::new(), 0),
    }
}

/// Whether a question's message says nothing beyond that the provider waits.
fn waits_only(message: &str) -> bool {
    let message = message.trim();
    message.is_empty() || QUESTION_WAITING.contains(&message)
}

/// The longest header a question may carry beside it and still read whole
/// without it, as Claude's `Auth method` above `Which method?`.
const QUESTION_HEADER_CHARS: usize = 40;

/// The tool and what it acts on: `Bash: cargo test`, `Edit src/lib.rs`.
/// Whole for a command, or a call with a single argument: an edit's patch,
/// a reason without the command, or arguments left out of the line are
/// read in the conversation.
fn approval(request: &Request, directory: Option<&Path>) -> Read {
    // Agents name a call in Markdown, often a command in backticks.
    let title = prose(&request.title);
    let tool = title.strip_prefix("Claude: ").unwrap_or(&title).trim();
    let (prose_text, fence) = split_fence(scanned(&request.description));
    let joined = |target: &str| match (tool.is_empty(), target.is_empty()) {
        (_, true) => tool.to_owned(),
        (true, false) => target.to_owned(),
        (false, false) => format!("{tool}: {target}"),
    };
    match fence {
        // An edit's patch does not say which file it is for; the lines
        // before it name each one.
        Some(("diff", _)) => {
            let paths: Vec<&str> = prose_text
                .lines()
                .map(str::trim)
                .filter(|line| looks_like_path(line))
                .collect();
            match paths.split_first() {
                Some((first, rest)) => {
                    Read::part(format!("{tool} {}", relative(first, directory)), rest.len())
                }
                None => Read::part(tool.to_owned(), 0),
            }
        }
        // A command of one line reads whole; the lines of a longer one are
        // joined, which would read as another command.
        Some(("sh" | "bash", command)) => {
            let command = command.trim();
            if command.contains('\n') {
                Read::part(joined(command), 0)
            } else {
                Read::whole(joined(command))
            }
        }
        // Other arguments read one to a line, as `key: value`.
        Some((_, arguments)) => {
            let (value, members) = argument(arguments);
            let text = joined(&relative(&value, directory));
            if members == 1 {
                Read::whole(text)
            } else {
                Read::part(text, 0)
            }
        }
        // Codex asks to run a command after the reason it gives, followed by
        // where it would run.
        None => {
            if let Some((command, whole)) = command_before_directory(prose_text) {
                // A child agent's request keeps the name of the agent asking.
                let asker = tool.strip_suffix("Command approval").unwrap_or_default();
                let text = format!("{asker}Run: {command}");
                return if whole {
                    Read::whole(text)
                } else {
                    Read::part(text, 0)
                };
            }
            // Otherwise the description is the command or the files a call
            // acts on, or a reason; it is read literally, not as Markdown.
            let mut lines = prose_text.lines().map(str::trim).filter(|line| said(line));
            let Some(first) = lines.next() else {
                return Read::part(tool.to_owned(), 0);
            };
            // A list's item reads without its marker.
            let first = first.strip_prefix("- ").unwrap_or(first);
            let more = if looks_like_path(first) {
                lines.filter(|line| looks_like_path(line)).count()
            } else {
                0
            };
            let target = relative(&presentation::line(first, SUMMARY_CHARS), directory);
            // A call's title often already names what it acts on.
            let titled = relative_within(tool, directory);
            if titled.contains(&target) {
                Read::part(titled, more)
            } else {
                Read::part(joined(&target), more)
            }
        }
    }
}

/// The argument that says what a call acts on. Claude's arguments arrive
/// in alphabetical order, so the first is not the most telling one; a
/// value under a key that looks secret is never read. Also how many
/// arguments say something, a secret one among them.
fn argument(arguments: &str) -> (String, usize) {
    const TELLING: [&str; 9] = [
        "command",
        "url",
        "file_path",
        "notebook_path",
        "pattern",
        "query",
        "path",
        "description",
        "prompt",
    ];
    let mut lines = arguments.lines().peekable();
    let mut members = Vec::new();
    let mut hidden = 0;
    while let Some(line) = lines.next() {
        // A value of several lines, or an argument that isn't `key: value`,
        // is more than the line shows.
        if line.starts_with(char::is_whitespace) {
            hidden += usize::from(!line.trim().is_empty());
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            hidden += usize::from(!line.trim().is_empty());
            continue;
        };
        if !is_key(key) {
            hidden += 1;
            continue;
        }
        if secret(key) {
            hidden += 1;
            continue;
        }
        let mut value = value.trim().to_owned();
        // A value too long for its key's line follows it, indented.
        if value.is_empty()
            && let Some(next) = lines
                .peek()
                .filter(|next| next.starts_with(char::is_whitespace))
        {
            let next = next.trim();
            value = next.strip_prefix("- ").unwrap_or(next).to_owned();
        }
        if said(&value) {
            members.push((key, value));
        } else if !value.is_empty() {
            // A value that only reads as a heading or a placeholder still
            // goes to the call.
            hidden += 1;
        }
    }
    let value = TELLING
        .iter()
        .find_map(|telling| members.iter().find(|(key, _)| key == telling))
        .or(members.first())
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    (value, members.len() + hidden)
}

/// The command in a description Codex writes as its reason on the first
/// line, then the command, then `Working directory: …`, then any further
/// permissions it asks for. A command of several lines, such as a heredoc,
/// reads as its first line and an ellipsis. Also whether that line is all
/// the description asks: one line of command, nothing after where it
/// runs, and no other line that could be taken for where it runs, as a
/// reason the model wrote can hold.
fn command_before_directory(text: &str) -> Option<(String, bool)> {
    const DIRECTORY: &str = "Working directory: ";
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|line| line.starts_with(DIRECTORY))?;
    let mut command = lines
        .get(1..at)?
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty());
    let first = command.next()?;
    if first == "(command not supplied)" {
        return None;
    }
    let several = command.next().is_some();
    let directories = lines
        .iter()
        .filter(|line| line.trim_start().starts_with("Working directory:"))
        .count();
    let after = lines[at + 1..].iter().any(|line| !line.trim().is_empty());
    let whole = !several && directories == 1 && !after;
    Some(if several {
        (format!("{first} …"), whole)
    } else {
        (first.to_owned(), whole)
    })
}

/// Whether a line says something rather than introducing what follows or
/// standing for a value the provider left out.
fn said(line: &str) -> bool {
    !line.is_empty() && !line.ends_with(':') && !line.ends_with("(not supplied)")
}

fn secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "key"
        || key.ends_with("_key")
        || key.ends_with("-key")
        || key.ends_with("apikey")
        || [
            "token",
            "secret",
            "password",
            "passwd",
            "authorization",
            "credential",
            "cookie",
        ]
        .iter()
        .any(|word| key.contains(word))
}

/// What the request is called, or the start of what it says, when nothing
/// more particular can be read from it.
fn fallback(request: &Request) -> String {
    let said = first_line(scanned(&request.description));
    if said.is_empty() {
        presentation::line(&request.title, SUMMARY_CHARS)
    } else {
        said
    }
}

/// `text` up to the opening line of its first fenced block, and that block's
/// language and contents. The block runs to the last closing line, as the
/// conversation shows it, so a fence inside a command belongs to it; or to
/// the end of what was read.
fn split_fence(text: &str) -> (&str, Option<(&str, &str)>) {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(language) = line.trim_start().strip_prefix("```") {
            let body = &text[offset + line.len()..];
            let end = body
                .rmatch_indices("\n```")
                .next()
                .map_or(body.len(), |(at, _)| at);
            let body = body[..end].strip_suffix('\n').unwrap_or(&body[..end]);
            let body = if body.starts_with("```") { "" } else { body };
            return (&text[..offset], Some((language.trim(), body)));
        }
        offset += line.len();
    }
    (text, None)
}

/// The first line that says something, as plain text without its Markdown.
fn first_line(text: &str) -> String {
    text.lines()
        .map(presentation::preview)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Markdown `text` as plain text in a line.
fn prose(text: &str) -> String {
    presentation::preview(text)
}

fn scanned(text: &str) -> &str {
    &text[..text.floor_char_boundary(SCANNED_BYTES)]
}

fn looks_like_path(line: &str) -> bool {
    !line.is_empty()
        && !line.contains(char::is_whitespace)
        && (line.contains('/') || line.contains('.'))
}

/// A `readable` argument key: a name, not the start of a sentence.
fn is_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '-'))
}

/// `text` with each path inside `directory` named relative to it.
fn relative_within(text: &str, directory: Option<&Path>) -> String {
    let Some(prefix) = directory
        .and_then(Path::to_str)
        .map(|directory| format!("{}/", directory.trim_end_matches('/')))
        .filter(|prefix| prefix.len() > 1)
    else {
        return text.to_owned();
    };
    text.replace(&prefix, "")
}

/// `path` relative to `directory` when it lies inside it.
fn relative(path: &str, directory: Option<&Path>) -> String {
    directory
        .and_then(|directory| Path::new(path).strip_prefix(directory).ok())
        .filter(|inside| !inside.as_os_str().is_empty())
        .map_or_else(
            || path.to_owned(),
            |inside| inside.to_string_lossy().into_owned(),
        )
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
#[path = "request_summary_tests.rs"]
mod tests;
