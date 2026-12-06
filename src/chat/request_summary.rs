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

use super::{Request, RequestKind};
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
}

impl Request {
    /// This request in a line, with paths inside `directory`, the session's
    /// own, named relative to it. `None` when the request says nothing a
    /// line could carry.
    pub fn summary(&self, directory: Option<&Path>) -> Option<RequestSummary> {
        let (text, more) = match self.kind {
            RequestKind::Question => question(self),
            RequestKind::Approval => approval(self, directory),
            RequestKind::Plan => (first_line(scanned(&self.description)), 0),
            RequestKind::Consent => (String::new(), 0),
        };
        let text = if text.is_empty() {
            fallback(self)
        } else {
            text
        };
        let ending = if more > 0 {
            format!("(+{more} more)")
        } else {
            String::new()
        };
        let summary = presentation::line_ending_with(&text, &ending, SUMMARY_CHARS);
        (!summary.is_empty() && !text.is_empty()).then_some(RequestSummary {
            kind: self.kind,
            summary,
        })
    }
}

/// The first question, and how many more the request asks.
fn question(request: &Request) -> (String, usize) {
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
            return (message, 0);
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
        (!question.is_empty()).then(|| prose(scanned(question)))
    });
    match asked {
        Some(asked) => (asked, request.fields.len() - 1),
        None => (String::new(), 0),
    }
}

/// The tool and what it acts on: `Bash: cargo test`, `Edit src/lib.rs`.
fn approval(request: &Request, directory: Option<&Path>) -> (String, usize) {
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
                    (format!("{tool} {}", relative(first, directory)), rest.len())
                }
                None => (tool.to_owned(), 0),
            }
        }
        // A command reads whole, its lines joined.
        Some(("sh" | "bash", command)) => (joined(command.trim()), 0),
        // Other arguments read one to a line, as `key: value`.
        Some((_, arguments)) => (joined(&relative(&argument(arguments), directory)), 0),
        // Codex asks to run a command after the reason it gives, followed by
        // where it would run.
        None => {
            if let Some(command) = command_before_directory(prose_text) {
                // A child agent's request keeps the name of the agent asking.
                let asker = tool.strip_suffix("Command approval").unwrap_or_default();
                return (format!("{asker}Run: {command}"), 0);
            }
            // Otherwise the description is the command or the files a call
            // acts on, or a reason; it is read literally, not as Markdown.
            let mut lines = prose_text.lines().map(str::trim).filter(|line| said(line));
            let Some(first) = lines.next() else {
                return (tool.to_owned(), 0);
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
                (titled, more)
            } else {
                (joined(&target), more)
            }
        }
    }
}

/// The argument that says what a call acts on. Claude's arguments arrive
/// in alphabetical order, so the first is not the most telling one; a
/// value under a key that looks secret is never read.
fn argument(arguments: &str) -> String {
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
    while let Some(line) = lines.next() {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !is_key(key) || secret(key) {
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
        }
    }
    TELLING
        .iter()
        .find_map(|telling| members.iter().find(|(key, _)| key == telling))
        .or(members.first())
        .map(|(_, value)| presentation::line(value, SUMMARY_CHARS))
        .unwrap_or_default()
}

/// The command in a description Codex writes as its reason on the first
/// line, then the command, then `Working directory: …`. A command of several
/// lines, such as a heredoc, reads as its first line and an ellipsis.
fn command_before_directory(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.starts_with("Working directory: "))?;
    let mut command = lines
        .get(1..at)?
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty());
    let first = command.next()?;
    if first == "(command not supplied)" {
        return None;
    }
    Some(match command.next() {
        Some(_) => format!("{first} …"),
        None => first.to_owned(),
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
/// language and contents, to its closing line or the end of what was read.
fn split_fence(text: &str) -> (&str, Option<(&str, &str)>) {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(language) = line.trim_start().strip_prefix("```") {
            let body = &text[offset + line.len()..];
            let end = body
                .match_indices("\n```")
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
