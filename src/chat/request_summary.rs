//! A pending request in one line, for a list that says what each waiting
//! session asks without opening it: the question, the tool and what it acts
//! on, or the plan's first line.
//!
//! Providers describe a request in their own shapes, so this reads the
//! request as the conversation shows it. A question can live in the field's
//! description, an older field's label, or the request's own message.
//! Claude ends an approval's description with its command or its arguments
//! in a fenced block, after the paths an edit touches. Only the start of a
//! long description is read.
//!
//! What an approval does is never read back from that text, which holds
//! whatever the model wrote, fences included. The provider's adapter states
//! it from the call it was asked about, as an [`ApprovalLine`]; only such a
//! line can show the whole approval and offer it in one tap. An approval it
//! doesn't state whole is read from the parts the adapter took apart from the
//! call, its [`Subject`], with a mark for what the line leaves out. Only a
//! request without either, such as an older helper's, is read from its text.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::subject::{ACCESS, FOLDER, NETWORK, WRITES_IN};
use super::{ChangeKind, PlainAnswer, QuickAnswer, Request, RequestKind, Subject};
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
    /// with [`crate::terminal::ipc::named::MobileSessions`] or
    /// [`crate::terminal::ipc::named::ChatPendingRequests`].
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

/// What an approval would do, as its provider states it from the call it
/// asks about rather than as read back from the request's text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalLine {
    /// Who would act: `Bash`, `Run`, a tool's name.
    pub tool: String,
    pub target: ApprovalTarget,
    /// Whether the line is all the approval does: the call carries no
    /// argument, flag or place to run that the line leaves out.
    pub whole: bool,
}

/// What an approved call would act on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalTarget {
    /// A command, run as written in the session's working directory.
    Command(String),
    /// A call's only argument; a path inside the session's directory is
    /// named relative to it.
    Argument(String),
}

impl ApprovalLine {
    /// A call of `tool` whose input is a single argument the line can show:
    /// a value under a key that doesn't look secret. The line is the whole
    /// call when the value is shown exactly. `None` for any other input.
    pub fn single_argument(tool: &str, input: &serde_json::Value) -> Option<Self> {
        let object = input.as_object()?;
        let [(key, value)] = object.iter().collect::<Vec<_>>()[..] else {
            return None;
        };
        // A number or a flag means nothing without its key, which the line
        // leaves out, so it shows but never makes the call whole.
        let (value, telling) = match value {
            serde_json::Value::String(value) => (value.clone(), true),
            serde_json::Value::Number(number) => (number.to_string(), false),
            serde_json::Value::Bool(flag) => (flag.to_string(), false),
            _ => return None,
        };
        // Spaces around the value go to the call but not into the line.
        let whole = telling && value.trim() == value;
        (!secret(key) && !value.trim().is_empty()).then(|| Self {
            tool: tool.to_owned(),
            target: ApprovalTarget::Argument(value),
            whole,
        })
    }
}

/// How the conversation's provider reads a pending request, from the call
/// it asked about, kept while the request waits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestReading {
    /// What an approval would do; see [`ApprovalLine`].
    pub line: Option<ApprovalLine>,
    /// The provider's plain reading of each action, by ID; an action
    /// without one is never offered in one tap. See [`PlainAnswer`].
    pub answers: BTreeMap<String, PlainAnswer>,
}

impl Request {
    /// This request in a line, with paths inside `directory`, the session's
    /// own, named relative to it, and the answers it offers in one tap as
    /// `reading`, its provider's, reads them. `None` when the request says
    /// nothing a line could carry. A request without a reading offers no
    /// answer in one tap.
    pub fn summary(
        &self,
        directory: Option<&Path>,
        reading: Option<&RequestReading>,
    ) -> Option<RequestSummary> {
        let line = reading.and_then(|reading| reading.line.as_ref());
        let Read {
            text,
            more,
            mut besides,
            whole,
        } = self.reading(directory, line);
        let (text, whole) = if text.is_empty() {
            (fallback(self), false)
        } else {
            (text, whole)
        };
        if more > 0 {
            besides.insert(0, format!("+{more} more"));
        }
        let ending = if besides.is_empty() {
            String::new()
        } else {
            format!("({})", besides.join(", "))
        };
        let summary = presentation::line_ending_with(&text, &ending, SUMMARY_CHARS);
        // The line shows the whole request only when nothing was cut from
        // it or left for another line.
        let whole = whole
            && besides.is_empty()
            && self.shows_plainly()
            && self
                .subject
                .as_ref()
                .is_none_or(|subject| subject.is_whole())
            && presentation::line(&text, SUMMARY_CHARS * 64) == summary;
        let read = |action: &str| reading.and_then(|reading| reading.answers.get(action).copied());
        (!summary.is_empty() && !text.is_empty()).then(|| RequestSummary {
            kind: self.kind,
            summary,
            id: self.id.clone(),
            token: self.token(),
            quick: self.quick_answers(whole, read),
        })
    }

    /// The first line of what [`Self::summary`] reads, at most
    /// [`SUMMARY_CHARS`] characters and cut with an ellipsis: what a record
    /// of the request keeps. A longer command's later lines are left out,
    /// since a record outlasts the conversation and they may hold what it
    /// should not keep. Empty when the request says nothing a line can carry.
    pub fn headline(&self) -> String {
        let text = self.reading(None, None).text;
        let text = if text.is_empty() {
            fallback(self)
        } else {
            text
        };
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let first = self.redact_approval(lines.next().unwrap_or_default());
        let ending = if lines.next().is_some() { "…" } else { "" };
        presentation::line_ending_with(&first, ending, SUMMARY_CHARS)
    }

    /// A title kept in a decision may itself name the command.
    pub(crate) fn recorded_title(&self) -> String {
        let title = if self.kind == RequestKind::Approval {
            scanned(&self.title)
        } else {
            &self.title
        };
        self.redact_approval(title).into_owned()
    }

    fn redact_approval<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.kind != RequestKind::Approval {
            return Cow::Borrowed(text);
        }
        // Look at the same characters that can appear in the saved headline,
        // even if the provider inserted control sequences inside a key.
        let plain = presentation::line(text, SCANNED_BYTES);
        redact_credentials(&plain).map_or(Cow::Borrowed(text), Cow::Owned)
    }

    /// What the request's line reads, from the provider's own `line` for an
    /// approval when it gave one.
    fn reading(&self, directory: Option<&Path>, line: Option<&ApprovalLine>) -> Read {
        match self.kind {
            RequestKind::Question => question(self),
            RequestKind::Approval => match (line, self.subject.as_deref()) {
                (Some(line), _) if line.whole => stated(line, directory),
                (_, Some(subject)) => apart(self, subject, directory),
                (Some(line), None) => stated(line, directory),
                (None, None) => approval(self, directory),
            },
            RequestKind::Plan => Read::part(first_line(scanned(&self.description)), 0),
            RequestKind::Consent => Read::part(String::new(), 0),
        }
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
/// the same kind it holds, what else it asks for that the line only names,
/// and whether the line says all a person would need to read to answer it.
struct Read {
    text: String,
    more: usize,
    besides: Vec<String>,
    whole: bool,
}

impl Read {
    fn part(text: String, more: usize) -> Self {
        Self {
            text,
            more,
            besides: Vec::new(),
            whole: false,
        }
    }

    fn whole(text: String) -> Self {
        Self {
            whole: true,
            ..Self::part(text, 0)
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
    if message_first
        && (!QUESTION_WAITING.contains(&request.description.as_str()) || request.fields.is_empty())
    {
        let message = prose(scanned(&request.description));
        // A form whose fields have only titles keeps its question there,
        // and some providers send no message beside it.
        if !message.is_empty() || request.fields.is_empty() {
            // Oh My Pi titles what it asks to confirm or choose, and the
            // message may only add to that: "Delete the branch?".
            let titled = request.fields.iter().any(|field| !field.label.is_empty())
                || request.actions.iter().any(|action| action.label == CONFIRM);
            let title = if titled {
                prose(scanned(&request.title))
            } else {
                String::new()
            };
            let said = said_in_full(&request.description, &message)
                && (!titled || said_in_full(&request.title, &title))
                && request
                    .fields
                    .iter()
                    .all(|field| field.description.trim().is_empty());
            return Read {
                whole: said,
                ..Read::part(under(&title, &message), 0)
            };
        }
    }
    let asked = request.fields.iter().find_map(|field| {
        let [label, description] = [field.label.trim(), field.description.trim()];
        // Claude uses the full question as its field ID. Older requests
        // put that text in the label and the header in the description.
        let claude_prompt = request.description == CLAUDE_QUESTION_WAITING
            && field.description == field.id
            && !description.is_empty();
        let question = if claude_prompt || (description.ends_with('?') && !label.ends_with('?')) {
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
        let asked = prose(scanned(question));
        let whole = other.chars().count() <= QUESTION_HEADER_CHARS
            && !other.contains('\n')
            && waits_only(&request.description)
            && said_in_full(question, &asked);
        (!question.is_empty()).then_some((asked, whole))
    });
    match asked {
        Some((asked, whole)) => Read {
            whole,
            ..Read::part(asked, request.fields.len() - 1)
        },
        None => Read::part(String::new(), 0),
    }
}

/// What the action that confirms a question is called, where the question has
/// no fields: its title is then part of what it asks.
pub const CONFIRM: &str = "Confirm";

/// `title` and what is said under it, once when both say the same.
fn under(title: &str, message: &str) -> String {
    if title.is_empty() || message == title {
        message.to_owned()
    } else if message.is_empty() {
        title.to_owned()
    } else if title.ends_with(['?', ':', '.', '!']) {
        format!("{title} {message}")
    } else {
        format!("{title}: {message}")
    }
}

/// Whether `read`, Markdown `text` as plain text, leaves out nothing but the
/// backticks around code: a star may be a glob, and a link leads somewhere.
fn said_in_full(text: &str, read: &str) -> bool {
    let said = |text: &str| {
        text.chars()
            .filter(|character| !character.is_whitespace() && *character != '`')
            .collect::<String>()
    };
    said(text) == said(read)
}

/// Whether a question's message says nothing beyond that the provider waits.
fn waits_only(message: &str) -> bool {
    let message = message.trim();
    message.is_empty() || QUESTION_WAITING.contains(&message)
}

/// The longest header a question may carry beside it and still read whole
/// without it, as Claude's `Auth method` above `Which method?`.
const QUESTION_HEADER_CHARS: usize = 40;

/// An approval as its provider states it: `Bash: cargo test`. Whole when the
/// provider says the line is all the call does, and the line holds it as
/// written: a command of several lines, or one the line would change by
/// dropping a character or a run of spaces, is read in the conversation.
fn stated(line: &ApprovalLine, directory: Option<&Path>) -> Read {
    let target = match &line.target {
        ApprovalTarget::Command(command) => command.trim().to_owned(),
        ApprovalTarget::Argument(value) => relative(value.trim(), directory),
    };
    let (first, several) = first_said(&target);
    let text = under_tool(&line.tool, first);
    let text = if several { format!("{text} …") } else { text };
    let literal = !first.is_empty()
        && !several
        && !text.chars().any(presentation::hides)
        && presentation::line(&text, SUMMARY_CHARS) == text;
    Read {
        whole: line.whole && literal,
        ..Read::part(text, 0)
    }
}

/// What an approval asks, from the parts its adapter took apart from the
/// call, never from what the agent wrote about it: the folder it asks to
/// write in, the command, the files, or the access. What the line leaves out
/// is named after it, so it never reads as less than is asked. Never whole:
/// only the adapter says that, in an [`ApprovalLine`].
fn apart(request: &Request, subject: &Subject, directory: Option<&Path>) -> Read {
    let title = heading(&request.title);
    let named = title.strip_prefix("Claude: ");
    // Any other title is the agent's own wording, which can name another act
    // than the call it stands over.
    let own_words = named.is_none();
    let title = named.unwrap_or(&title).trim();
    // Codex titles the request, not the tool; a child agent's keeps the name
    // of the agent asking.
    let codex_command = title.strip_suffix("Command approval");
    let codex_files = title.strip_suffix("File change approval");
    let detail = |label: &str| {
        subject
            .details
            .iter()
            .find(|detail| detail.label == label)
            .map(|detail| scanned(&detail.value))
    };
    let literal = scanned(&subject.literal);
    let folder = detail(FOLDER);
    let files = detail("Files").or(detail("File"));
    // A command says where it runs; one asked with the changes it is
    // expected to make is still what runs.
    let command = !literal.trim().is_empty()
        && codex_files.is_none()
        && (folder.is_some() || title == "Bash" || !subject.changes.is_empty());

    // Whether the call has arguments the line doesn't show.
    let mut dropped = false;
    let mut read = if command {
        let tool = match codex_command {
            Some(asker) => format!("{asker}Run"),
            None => title.to_owned(),
        };
        let (first, several) = first_said(literal);
        let first = if several {
            format!("{first} \u{2026}")
        } else {
            first.to_owned()
        };
        // An agent often titles the call with the command itself.
        let text = if tool == first || tool == format!("Run {first}") {
            tool
        } else if own_words && codex_command.is_none() {
            under_tool(&tool, &format!("run {first}"))
        } else {
            under_tool(&tool, &first)
        };
        Read::part(text, 0)
    } else if let Some(access) = detail(ACCESS) {
        let lines: Vec<&str> = access.lines().map(str::trim).collect();
        Read::part(under_tool(title, &lines.join(", ")), 0)
    } else if let Some(root) = detail(WRITES_IN) {
        let asker = codex_files.unwrap_or_default();
        let root = root.lines().map(str::trim).collect::<Vec<_>>().join(" ");
        let place = if directory.is_some_and(|directory| Path::new(&root) == directory) {
            "the session\u{2019}s folder".to_owned()
        } else {
            relative(&root, directory)
        };
        let mut read = Read::part(format!("{asker}Write anywhere in {place}"), 0);
        let deleted = subject
            .changes
            .iter()
            .filter(|change| change.kind == ChangeKind::Deleted)
            .count();
        match subject.changes.len() {
            0 => {}
            1 if deleted == 1 => read.besides.push("deletes 1 file now".into()),
            count if deleted > 0 => read
                .besides
                .push(format!("changes {count} files now, deletes {deleted}")),
            1 => read.besides.push("changes 1 file now".into()),
            count => read.besides.push(format!("changes {count} files now")),
        }
        read
    } else if !subject.changes.is_empty() {
        changed(title, own_words, codex_files, subject, directory)
    } else if let (Some(asker), Some(network)) = (codex_command, detail(NETWORK)) {
        Read::part(format!("{asker}Use the network: {network}"), 0)
    } else {
        let mut files = files.into_iter().flat_map(str::lines).map(str::trim);
        let file = files.next();
        let shown = file.map_or_else(|| argument(literal), str::to_owned);
        dropped = literal.len() < subject.literal.len() || says_more(literal, &shown);
        let target = relative(&shown, directory);
        let act = act(&subject.heading);
        let titled = relative_within(title, directory);
        let text = if names(&titled, &target) && act.is_none_or(|act| opens_with(&titled, act)) {
            titled
        } else {
            let target = match act {
                Some(act) => format!("{act} {target}").trim_end().to_owned(),
                None => target,
            };
            under_tool(&titled, &target)
        };
        Read::part(text, files.count())
    };

    // What else is asked, in a few words each.
    let named = |what: &str, value: &str| {
        if value.contains('\n') || value.chars().count() > BESIDE_CHARS {
            format!("{what} named in the request")
        } else {
            format!("{what} {value}")
        }
    };
    let mut others = dropped || !subject.is_whole();
    for detail in &subject.details {
        let value = detail.value.trim();
        match detail.label.as_str() {
            FOLDER if !command => {}
            FOLDER if value == "Not stated" => read.besides.push("folder not stated".into()),
            FOLDER => {
                if directory.is_some_and(|directory| Path::new(value) != directory) {
                    read.besides.push(named("in", &relative(value, directory)));
                }
            }
            NETWORK if command => read.besides.push(named("network:", value)),
            NETWORK | ACCESS | WRITES_IN | "File" | "Files" | "Tool" => {}
            _ => others = true,
        }
    }
    // A patch's notes say what one always leaves open; any other's say what
    // it is asked with beyond its words.
    others |= subject.changes.is_empty() && !subject.notes.is_empty();
    if command && !subject.changes.is_empty() {
        read.besides.push("changes files".into());
    }
    if others {
        read.besides.push("asks for more".into());
    }
    read
}

/// The longest value named after a summary's line.
const BESIDE_CHARS: usize = 48;

/// What a call does by its adapter's reading, where the heading says: an
/// agent's own title can say something milder.
fn act(heading: &str) -> Option<&'static str> {
    [
        (" wants to run a command", "run a command"),
        (" wants to edit a file", "edit"),
        (" wants to delete a file", "delete"),
        (" wants to move a file", "move"),
        (" wants to read a file", "read"),
        (" wants to search files", "search"),
        (" wants to fetch from the web", "fetch"),
    ]
    .into_iter()
    .find_map(|(ending, act)| heading.ends_with(ending).then_some(act))
}

/// Whether `title` begins with the word or words of `act`.
fn opens_with(title: &str, act: &str) -> bool {
    title
        .to_lowercase()
        .strip_prefix(act)
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

/// Whether a call's `arguments`, one to a line, say more than `shown`.
fn says_more(arguments: &str, shown: &str) -> bool {
    arguments
        .lines()
        .filter(|line| !line.trim().is_empty())
        .any(|line| {
            let value = line
                .split_once(':')
                .filter(|(key, _)| is_key(key))
                .map_or(line, |(_, value)| value);
            // A key alone, with its value on the lines below it.
            !value.trim().is_empty() && value.trim() != shown.trim()
        })
}

/// The files an approval changes: `Edit src/lib.rs`. One it deletes is named
/// first, and what becomes of a deleted or moved file is always said, as is
/// what becomes of any the agent titles in its `own_words`.
fn changed(
    title: &str,
    own_words: bool,
    codex: Option<&str>,
    subject: &Subject,
    directory: Option<&Path>,
) -> Read {
    let deleted = |change: &&super::FileChange| change.kind == ChangeKind::Deleted;
    let Some(change) = subject
        .changes
        .iter()
        .find(deleted)
        .or(subject.changes.first())
    else {
        return Read::part(title.to_owned(), 0);
    };
    let more = subject.changes.len() - 1;
    let path = relative(&change.path, directory);
    let (verb, target) = match &change.kind {
        ChangeKind::Added => ("Add", path),
        ChangeKind::Updated => ("Edit", path),
        ChangeKind::Deleted => ("Delete", path),
        ChangeKind::Renamed { from } => (
            "Move",
            format!("{} \u{2192} {path}", relative(from, directory)),
        ),
    };
    if let Some(asker) = codex {
        return Read::part(format!("{asker}{verb} {target}"), more);
    }
    let moves = matches!(
        change.kind,
        ChangeKind::Deleted | ChangeKind::Renamed { .. }
    );
    let titled = relative_within(title, directory);
    let verb = verb.to_lowercase();
    let target = if moves || (own_words && !opens_with(&titled, &verb)) {
        format!("{verb} {target}")
    } else {
        target
    };
    let text = if names(&titled, &target) {
        titled
    } else if titled.contains(char::is_whitespace) {
        under_tool(&titled, &target)
    } else {
        format!("{titled} {target}")
    };
    Read::part(text, more)
}

/// A request's title as plain text: read as Markdown only where that leaves
/// out nothing but backticks, since a star in it may be a glob.
fn heading(title: &str) -> String {
    let title = scanned(title);
    let read = prose(title);
    if said_in_full(title, &read) {
        read
    } else {
        presentation::line(title, SCANNED_BYTES)
    }
}

/// `tool: target`, or the one there is.
fn under_tool(tool: &str, target: &str) -> String {
    match (tool.is_empty(), target.is_empty()) {
        (_, true) => tool.to_owned(),
        (true, false) => target.to_owned(),
        (false, false) => format!("{tool}: {target}"),
    }
}

/// The first line of `text` that says anything, and whether another does.
fn first_said(text: &str) -> (&str, bool) {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or_default();
    (first, lines.next().is_some())
}

/// Whether `title` already names `target`, as words of its own: "Read
/// tools.rs" doesn't name the file `s`.
fn names(title: &str, target: &str) -> bool {
    let (title, target) = (title.to_lowercase(), target.to_lowercase());
    let within =
        |character: char| character.is_alphanumeric() || matches!(character, '_' | '-' | '/' | '.');
    target.is_empty()
        || title.match_indices(&target).any(|(at, _)| {
            !title[..at].ends_with(within) && !title[at + target.len()..].starts_with(within)
        })
}

/// The tool and what it acts on, read from what the request shows:
/// `Bash: cargo test`, `Edit src/lib.rs`. Never whole: the text holds what
/// the model wrote, which can look like a command it doesn't run.
fn approval(request: &Request, directory: Option<&Path>) -> Read {
    // Agents name a call in Markdown, often a command in backticks.
    let title = heading(&request.title);
    let tool = title.strip_prefix("Claude: ").unwrap_or(&title).trim();
    let (prose_text, fence) = split_fence(scanned(&request.description));
    let joined = |target: &str| under_tool(tool, target);
    match fence {
        // An edit's patch does not say which file it is for; the lines
        // just before it name each one, and all alike, absolute or not: a
        // reason above them, such as "Cleanup.", can look like a path too.
        Some(("diff", _)) => {
            let mut lines = prose_text
                .trim_end()
                .lines()
                .rev()
                .map(str::trim)
                .peekable();
            let absolute = lines.peek().is_some_and(|last| last.starts_with('/'));
            let paths: Vec<&str> = lines
                .take_while(|line| match absolute {
                    true => line.starts_with('/'),
                    false => looks_like_path(line) && !line.starts_with('/'),
                })
                .collect();
            match paths.split_last() {
                Some((first, rest)) => {
                    // Codex titles the request, not the tool; a child
                    // agent's keeps the name of the agent asking.
                    let tool = match tool.strip_suffix("File change approval") {
                        Some(asker) => format!("{asker}Edit"),
                        None => tool.to_owned(),
                    };
                    let target = relative(first, directory);
                    // An agent's own title often names the file already.
                    let titled = relative_within(&tool, directory);
                    let line = if names(&titled, &target) {
                        titled
                    } else {
                        format!("{tool} {target}")
                    };
                    Read::part(line, rest.len())
                }
                None => Read::part(tool.to_owned(), 0),
            }
        }
        // The lines of a longer command are joined, which would read as
        // another command.
        Some(("sh" | "bash", command)) => Read::part(joined(command.trim()), 0),
        // Other arguments read one to a line, as `key: value`.
        Some((_, arguments)) => Read::part(joined(&relative(&argument(arguments), directory)), 0),
        // Codex asks to run a command after the reason it gives, followed by
        // where it would run.
        None => {
            if let Some(command) = command_before_directory(prose_text) {
                // A child agent's request keeps the name of the agent asking.
                let asker = tool.strip_suffix("Command approval").unwrap_or_default();
                return Read::part(format!("{asker}Run: {command}"), 0);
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
            if names(&titled, &target) {
                Read::part(titled, more)
            } else {
                Read::part(joined(&target), more)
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
        // A value of several lines continues indented.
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
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

/// The command in a description Codex writes as its reason on the first
/// line, then the command, then `Working directory: …`, then any further
/// permissions it asks for. A command of several lines, such as a heredoc,
/// reads as its first line and an ellipsis.
fn command_before_directory(text: &str) -> Option<String> {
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
    Some(if command.next().is_some() {
        format!("{first} …")
    } else {
        first.to_owned()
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

/// `line` with the value of each credential assignment, option or header
/// replaced by `[redacted]`, or `None` when it names none. The rest of the
/// command stays readable: a value ends where the shell's word would, or for
/// a header at the end of the quoted argument holding it. A value whose end
/// can't be found, such as an unclosed quote, takes the rest of the line
/// with it.
pub fn redact_credentials(line: &str) -> Option<String> {
    let name_char =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.');
    let mut redacted = String::new();
    // Where the text not yet copied to `redacted` begins.
    let mut copied = 0;
    let mut end = 0;
    while let Some(start) = line[end..].find(name_char) {
        let start = end + start;
        end = start
            + line[start..]
                .find(|c| !name_char(c))
                .unwrap_or(line.len() - start);
        let name = &line[start..end];
        let tail = line[end..]
            .strip_prefix(['\'', '"'])
            .unwrap_or(&line[end..]);
        let delimiter = tail.trim_start();
        let assignment = ["+=", "=", ":"]
            .into_iter()
            .find(|&mark| delimiter.starts_with(mark));
        if !((name.starts_with('-') || assignment.is_some()) && credential_name(name)) {
            continue;
        }
        let after = assignment.map_or(end, |mark| line.len() - delimiter.len() + mark.len());
        let value = after + (line[after..].len() - line[after..].trim_start().len());
        // A header's value runs to the end of the argument that quotes it,
        // `-H 'Authorization: Bearer …'`, or else to the end of the line.
        let value_end = if assignment == Some(":") {
            match line[..start].chars().next_back() {
                Some(quote @ ('\'' | '"')) if !line[after..].trim_start().starts_with(quote) => {
                    line[value..].find(quote).map(|at| value + at)
                }
                // A quoted value, as JSON writes one, ends at its quote.
                _ => line[value..]
                    .chars()
                    .next()
                    .filter(|&quote| matches!(quote, '\'' | '"'))
                    .and_then(|quote| line[value + 1..].find(quote))
                    .map(|at| value + 1 + at + 1),
            }
        } else {
            word_end(line, value)
        };
        if value_end == Some(value) {
            // Nothing follows the name, so there is nothing to hide.
            continue;
        }
        redacted.push_str(&line[copied..value]);
        redacted.push_str("[redacted]");
        match value_end {
            Some(value_end) => (copied, end) = (value_end, value_end),
            None => return Some(redacted),
        }
    }
    (copied > 0).then(|| {
        redacted.push_str(&line[copied..]);
        redacted
    })
}

/// Where the shell word starting at `start` ends: at the first whitespace
/// outside quotes and not escaped. `None` when a quote is left open, as when
/// the line was cut short inside it.
fn word_end(line: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    let mut characters = line[start..].char_indices();
    while let Some((at, character)) = characters.next() {
        match (quote, character) {
            (None, character) if character.is_whitespace() => return Some(start + at),
            (None, '\\') | (Some('"'), '\\') => {
                characters.next();
            }
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), character) if character == open => quote = None,
            _ => {}
        }
    }
    quote.is_none().then_some(line.len())
}

fn credential_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    if matches!(name.as_str(), "pgpassword" | "mysql_pwd") {
        return true;
    }
    let mut parts = name.rsplit(['-', '_', '.']);
    match parts.next().unwrap_or_default() {
        "token" | "password" | "passwd" | "secret" | "credential" | "credentials"
        | "authorization" | "cookie" | "apikey" | "accesskey" | "privatekey" | "clientsecret"
        | "accesstoken" | "refreshtoken" | "authtoken" => true,
        "key" => matches!(
            parts.next(),
            None | Some("api" | "access" | "private" | "secret")
        ),
        _ => false,
    }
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
