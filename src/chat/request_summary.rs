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
//! An approval's line starts with what the call does, as its input and kind
//! say it, and marks what it leaves out. The agent's own words (a title, a
//! `description`, a leading comment) are never evidence of that: they stand
//! only after it, quoted, where the call itself doesn't tell. The adapter
//! states the act as an [`ApprovalLine`], which alone can show the whole
//! approval and offer it in one tap, or in the parts of a [`Subject`]. Only a
//! request without either, such as an older helper's, is read from its text.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::subject::{
    ACCESS, FOLDER, FOLDER_MOVED, FOLDER_OF_SUBAGENT, NETWORK, WRITES_IN, spelled_out,
};
use super::{ChangeKind, FileChange, PlainAnswer, QuickAnswer, Request, RequestKind, Subject};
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
    /// Unix milliseconds when this request was first observed, when known.
    #[serde(skip)]
    pub asked_at_ms: Option<u64>,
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
    /// A call of `tool` whose input is a single text under a name that says
    /// what the call acts on, which the line leaves out. The line is the
    /// whole call when the text is shown exactly. `None` for any other
    /// input: a name this doesn't know, such as `exclude`, may turn its
    /// meaning, and a number or a flag means nothing without its name.
    pub fn single_argument(tool: &str, input: &serde_json::Value) -> Option<Self> {
        let object = input.as_object()?;
        let [(key, value)] = object.iter().collect::<Vec<_>>()[..] else {
            return None;
        };
        let known = TELLING
            .iter()
            .any(|(_, names)| names.contains(&plain_key(key).as_str()));
        let value = value.as_str().filter(|value| !value.trim().is_empty())?;
        known.then(|| Self {
            tool: tool.to_owned(),
            target: ApprovalTarget::Argument(value.to_owned()),
            // Spaces around the value go to the call but not into the line, and
            // a name that has to be quoted is one to read before answering.
            whole: value.trim() == value && !super::readable::misleads(key),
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
        let read = self.reading(directory, line);
        let said = |part: &str| match self.kind {
            RequestKind::Approval => spelled_out(part).into_owned(),
            _ => part.to_owned(),
        };
        let ending = read.ending(said);
        let Read {
            text, words, whole, ..
        } = read;
        let (text, whole) = if text.is_empty() {
            (fallback(self), false)
        } else {
            (text, whole)
        };
        let [text, words] = [text, words].map(|part| said(&part));
        let summary = described(&text, &words, &ending);
        // The line shows the whole request only when nothing was cut from
        // it or left for another line.
        let whole = whole
            && ending.is_empty()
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
            asked_at_ms: None,
        })
    }

    /// The first line of what [`Self::summary`] reads, at most
    /// [`SUMMARY_CHARS`] characters and cut with an ellipsis: what a record
    /// of the request keeps. A longer command's later lines are left out,
    /// since a record outlasts the conversation and they may hold what it
    /// should not keep. What the line leaves out is named as there. Empty
    /// when the request says nothing a line can carry.
    pub fn headline(&self) -> String {
        let read = self.reading(None, None);
        let ending = read.ending(|part| self.redact_approval(part).into_owned());
        let Read { text, words, .. } = read;
        let text = if text.is_empty() {
            fallback(self)
        } else {
            text
        };
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let first = self.redact_approval(lines.next().unwrap_or_default());
        let mark = if lines.next().is_some() { "… " } else { "" };
        let ending = format!("{mark}{ending}");
        described(&first, &self.redact_approval(&words), &ending)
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

    /// What this asks in its own lines, up to `limit` bytes, for a record that
    /// lasts no longer than the text its reader was sent: the command, the
    /// files, each question or the plan. Anything else is read as in
    /// [`Self::headline`]. Credentials are left out, and characters that hide
    /// are written out, whatever kind it is.
    pub(crate) fn whole_ask(&self, limit: usize) -> WholeAsk {
        let read = self.reading(None, None);
        let mut besides = read.ending(|part| self.redact_approval(part).into_owned());
        let subject = self.subject.as_deref();
        let (form, text) = match self.kind {
            RequestKind::Plan => (AskForm::Plan, self.description.trim().to_owned()),
            RequestKind::Question | RequestKind::Consent => {
                besides.clear();
                (AskForm::Question, questions(self))
            }
            RequestKind::Approval => match subject {
                Some(subject) if runs_command(self, subject) => {
                    (AskForm::Command, subject.literal.trim_end().to_owned())
                }
                Some(subject) if !subject.changes.is_empty() && subject.literal.is_empty() => {
                    besides.clear();
                    (AskForm::Files, file_lines(&subject.changes))
                }
                _ => (AskForm::Other, String::new()),
            },
        };
        let (form, mut text) = if text.trim().is_empty() {
            besides.clear();
            (AskForm::Other, self.headline())
        } else {
            (form, text)
        };
        // Nothing past what is kept is read, however long the request is.
        let looked = text.floor_char_boundary(limit.saturating_mul(4));
        let mut cut = looked < text.len();
        text.truncate(looked);
        let plain = spelled_out(&text);
        text = redact_credentials(&plain).unwrap_or_else(|| plain.into_owned());
        cut |= crate::agent_execution::truncate(&mut text, limit);
        WholeAsk {
            form,
            text,
            besides,
            cut,
        }
    }

    fn redact_approval<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.kind != RequestKind::Approval {
            return Cow::Borrowed(text);
        }
        // Look at the same characters that can appear in the saved headline,
        // even if the provider inserted control sequences inside a key.
        let plain = presentation::line(&settled(text, SCANNED_BYTES), SCANNED_BYTES);
        redact_credentials(&plain).map_or_else(|| spelled_out(text), Cow::Owned)
    }

    /// What the request's line reads, from the provider's own `line` for an
    /// approval when it gave one.
    fn reading(&self, directory: Option<&Path>, line: Option<&ApprovalLine>) -> Read {
        match self.kind {
            RequestKind::Question => question(self),
            RequestKind::Approval => match (self.subject.as_deref(), line) {
                (Some(subject), line) => asked(self, subject, line, directory),
                (None, Some(line)) => stated(line, directory),
                (None, None) => from_text(self, directory),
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

/// What a request is about, which decides how its words are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskForm {
    /// A command, as it would run.
    Command,
    /// The files it would change, one to a line.
    Files,
    Question,
    /// A plan, in Markdown.
    Plan,
    /// Anything else, in a line; also one that a newer version records.
    #[serde(other)]
    Other,
}

/// See [`Request::whole_ask`].
pub(crate) struct WholeAsk {
    pub(crate) form: AskForm,
    pub(crate) text: String,
    /// What else is asked for that `text` doesn't say, in brackets.
    pub(crate) besides: String,
    pub(crate) cut: bool,
}

/// Whether what `subject` holds word for word is a command.
fn runs_command(request: &Request, subject: &Subject) -> bool {
    !subject.literal.trim().is_empty()
        && (request.title == "Claude: Bash"
            || subject.details.iter().any(|detail| detail.label == FOLDER))
}

/// Every question `request` asks, a line or more each.
fn questions(request: &Request) -> String {
    let message = request.description.trim();
    let mut asked: Vec<&str> = Vec::with_capacity(request.fields.len() + 1);
    if !message.is_empty() && !waits_only(message) {
        asked.push(message);
    }
    for field in &request.fields {
        let [label, description] = [field.label.trim(), field.description.trim()];
        let question = if description.is_empty() {
            label
        } else {
            description
        };
        if !question.is_empty() && question != request.title && !asked.contains(&question) {
            asked.push(question);
        }
    }
    if asked.is_empty() {
        return request.title.trim().to_owned();
    }
    asked.join("\n")
}

/// Each file `changes` touch, and what would happen to it.
fn file_lines(changes: &[FileChange]) -> String {
    let lines: Vec<String> = changes
        .iter()
        .map(|change| {
            let path = path_on_a_line(&change.path);
            match &change.kind {
                ChangeKind::Added => format!("Add {path}"),
                ChangeKind::Deleted => format!("Delete {path}"),
                ChangeKind::Updated => format!("Edit {path}"),
                ChangeKind::Renamed { from } => {
                    format!("Move {} \u{2192} {path}", path_on_a_line(from))
                }
            }
        })
        .collect();
    lines.join("\n")
}

/// `path` on one line, whatever it holds.
fn path_on_a_line(path: &str) -> String {
    crate::hidden_text::reveal_line(path).unwrap_or_else(|| path.to_owned())
}

/// What a summary reads from a request: its line, the agent's words for it
/// where the line doesn't tell enough, how many more things of the same kind
/// it holds, what else it asks for that the line only names, and whether the
/// line says all a person would need to read to answer it.
struct Read {
    text: String,
    words: String,
    more: usize,
    besides: Vec<String>,
    whole: bool,
}

impl Read {
    fn part(text: String, more: usize) -> Self {
        Self {
            text,
            words: String::new(),
            more,
            besides: Vec::new(),
            whole: false,
        }
    }

    /// What the line leaves out, in brackets after it, each part as `said`
    /// writes it. The last ones become "asks for more" where all of them
    /// would take the room of what is asked.
    fn ending(&self, said: impl Fn(&str) -> String) -> String {
        let more = (self.more > 0).then(|| format!("+{} more", self.more));
        let besides = self.besides.iter().map(|beside| said(beside));
        let mut named: Vec<String> = more.into_iter().chain(besides).collect();
        if named.is_empty() {
            return String::new();
        }
        loop {
            let ending = format!("({})", named.join(", "));
            if ending.chars().count() <= ENDING_CHARS {
                return ending;
            }
            if named.last().is_some_and(|last| last == ASKS_FOR_MORE) {
                named.pop();
            }
            named.pop();
            named.push(ASKS_FOR_MORE.into());
        }
    }
}

/// `text`, the agent's `words` for it as far as they fit, and `ending`, in a
/// line.
fn described(text: &str, words: &str, ending: &str) -> String {
    let text = &settled(text, 2 * SUMMARY_CHARS);
    // What stands around the words, and the least of them worth showing.
    const AROUND: usize = ", described as \u{201c}\u{201d} ".len();
    const LEAST: usize = 16;
    let taken = text.chars().count() + ending.chars().count() + AROUND;
    let room = SUMMARY_CHARS.saturating_sub(taken);
    if words.is_empty() || room < LEAST {
        return presentation::line_ending_with(text, ending, SUMMARY_CHARS);
    }
    // A quote among the words can't end them early.
    let words = presentation::line(&words.replace(['\u{201c}', '\u{201d}'], "\""), room);
    let text = format!("{text}, described as \u{201c}{words}\u{201d}");
    presentation::line_ending_with(&text, ending, SUMMARY_CHARS)
}

/// `text` with each run of blanks as one, up to `limit` characters: only the
/// start of a line is read, and blanks must not push the rest out unmarked.
fn settled(text: &str, limit: usize) -> String {
    let mut settled = String::new();
    let mut blank = false;
    let mut left = limit;
    for character in text.chars() {
        if presentation::is_blank(character) {
            blank = true;
            continue;
        }
        if left == 0 {
            settled.push('\u{2026}');
            break;
        }
        if std::mem::take(&mut blank) {
            settled.push(' ');
        }
        settled.push(character);
        left -= 1;
    }
    settled
}

/// What a provider says beside questions it asks in its fields, which tells
/// nothing more than that it waits.
pub const QUESTION_WAITING: [&str; 4] = [
    CLAUDE_QUESTION_WAITING,
    CLAUDE_SINGLE_QUESTION_WAITING,
    CODEX_QUESTION_WAITING,
    CODEX_OPTIONAL_QUESTION,
];
/// Claude's message beside several questions it asks.
pub const CLAUDE_QUESTION_WAITING: &str = "Claude is waiting for your answers.";
/// Claude's message beside one question it asks.
pub const CLAUDE_SINGLE_QUESTION_WAITING: &str = "Claude is waiting for your answer.";
/// Codex's message beside a question it waits on.
pub const CODEX_QUESTION_WAITING: &str = "Codex is waiting for your answer.";
/// Codex's message beside a question it goes on working through.
pub const CODEX_OPTIONAL_QUESTION: &str = "Optional question; Codex can continue while you answer.";

/// Whether `description` is Claude's waiting message beside one or several
/// questions.
pub fn is_claude_question_waiting(description: &str) -> bool {
    matches!(
        description,
        CLAUDE_QUESTION_WAITING | CLAUDE_SINGLE_QUESTION_WAITING
    )
}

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
            // A long title doesn't push out what it is asked about.
            let fits = message.is_empty()
                || title.chars().count() + message.chars().count() + 2 <= SUMMARY_CHARS;
            let said = fits
                && said_in_full(&request.description, &message)
                && (!titled || said_in_full(&request.title, &title))
                && request
                    .fields
                    .iter()
                    .all(|field| field.description.trim().is_empty());
            let title = if fits {
                title
            } else {
                presentation::line(&title, SUMMARY_CHARS / 2)
            };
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
        let claude_prompt = is_claude_question_waiting(&request.description)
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
    let (given, shown) = match &line.target {
        ApprovalTarget::Command(command) => (command, first_act(command)),
        ApprovalTarget::Argument(value) => (value, relative(&first_said(value), directory)),
    };
    let tool = tool_name(&line.tool);
    let text = format!("{tool}: {shown}");
    let literal = !shown.is_empty()
        && tool == line.tool
        && !given.trim().contains('\n')
        && !text.chars().any(presentation::hides)
        && presentation::line(&text, SUMMARY_CHARS) == text;
    Read {
        whole: line.whole && literal,
        ..Read::part(text, 0)
    }
}

/// What an approval asks, from the parts its adapter took apart from the
/// call: the command, the access, the files or the tool and its input. The
/// agent's own words, its title among them, are no evidence of any of it.
/// What the line leaves out is named after it, so it never reads as less
/// than is asked. Whole only as the adapter's own `line` is.
fn asked(
    request: &Request,
    subject: &Subject,
    line: Option<&ApprovalLine>,
    directory: Option<&Path>,
) -> Read {
    let detail = |label: &str| {
        subject
            .details
            .iter()
            .find(|detail| detail.label == label)
            .map(|detail| scanned(&detail.value))
    };
    let asker = asker(&request.title);
    let bash = request.title == "Claude: Bash";
    let wants = wants(subject);
    // Without the adapter's line, a literal is a command when it says where
    // it runs, or comes with the changes it is expected to make.
    let command = match line {
        Some(line) => matches!(line.target, ApprovalTarget::Command(_)),
        None => {
            !subject.literal.trim().is_empty()
                && (detail(FOLDER).is_some()
                    || (bash && wants == Some("run a command") && subject.unshown.is_empty())
                    || (!subject.changes.is_empty() && detail("Unknown kind").is_none()))
        }
    };

    // Whether the call asks for something the line doesn't name.
    let mut others = !subject.is_whole();
    let mut read = if let Some(line) = line {
        stated(line, directory)
    } else if command {
        let tool = if bash {
            "Bash".to_owned()
        } else {
            format!("{asker}Run")
        };
        let line = ApprovalLine {
            tool,
            target: ApprovalTarget::Command(subject.literal.clone()),
            whole: false,
        };
        stated(&line, directory)
    } else if let Some(access) = detail(ACCESS) {
        let access: Vec<&str> = access.lines().map(str::trim).collect();
        let access = access.join(", ");
        Read::part(format!("{asker}Additional permissions: {access}"), 0)
    } else if let Some(root) = detail(WRITES_IN) {
        let place = if directory.is_some_and(|directory| Path::new(root) == directory) {
            "the session\u{2019}s folder".to_owned()
        } else {
            relative(root, directory)
        };
        let mut read = Read::part(format!("{asker}Write anywhere in {place}"), 0);
        let count = files(&subject.changes);
        if count > 0 {
            let noun = if count == 1 { "file" } else { "files" };
            read.besides.push(format!("changes {count} {noun} now"));
            read.besides.extend(removals(&subject.changes));
        }
        read
    } else if !subject.changes.is_empty() {
        let mut read = changed(&subject.changes, wants == Some("write a file"), directory);
        read.text.insert_str(0, asker);
        read
    } else if let Some(network) = detail(NETWORK) {
        Read::part(format!("{asker}Use the network: {network}"), 0)
    } else {
        let (read, dropped) = called(subject, wants, detail("Tool"), directory);
        others |= dropped;
        read
    };

    // What else is asked, in a few words each.
    let whole = line.is_some_and(|line| line.whole);
    for detail in &subject.details {
        let value = detail.value.trim();
        match detail.label.as_str() {
            // The adapter calls a line whole only in the session's folder.
            FOLDER if !command || whole => {}
            FOLDER if value == "Not stated" => read.besides.push("folder not stated".into()),
            FOLDER => {
                if directory.is_some_and(|directory| Path::new(value) != directory) {
                    let folder = shortened(&relative(value, directory));
                    read.besides.push(format!("in {folder}"));
                }
            }
            NETWORK if command => read.besides.push(
                if value.contains('\n') || value.chars().count() > BESIDE_CHARS {
                    "network named in the request".into()
                } else {
                    format!("network: {value}")
                },
            ),
            "Tool" => read.besides.extend(tool_beside(value, command, subject)),
            NETWORK | ACCESS | WRITES_IN | "File" | "Files" => {}
            "Other settings" => match members(value) {
                Some(members) => {
                    // An agent's account of its own command asks for nothing.
                    let settings = members.iter().filter(|member| !own_words(member.key));
                    others |= also(settings, &mut read.besides);
                }
                None => others = true,
            },
            _ => others = true,
        }
    }
    if command && !subject.changes.is_empty() {
        read.besides.push("changes files".into());
    }
    // A patch's notes say what one always leaves open; any other's say what
    // it is asked with beyond its words.
    if subject.changes.is_empty() {
        let folder = |note: &String| [FOLDER_MOVED, FOLDER_OF_SUBAGENT].contains(&note.as_str());
        if subject.notes.iter().any(folder) {
            read.besides.push("folder may differ".into());
        }
        others |= !subject.notes.iter().all(folder);
    }
    if others || (line.is_some() && !whole && read.besides.is_empty()) {
        read.besides.push(ASKS_FOR_MORE.into());
    }
    read
}

/// The most of a line that what it leaves out may take, so that most of it
/// says what is asked.
const ENDING_CHARS: usize = 66;
/// The longest value named after a summary's line, which leaves room there
/// for "asks for more".
const BESIDE_CHARS: usize = 40;
/// How many arguments are named after a summary's line.
const BESIDE_ARGUMENTS: usize = 2;

/// Names the first of `arguments`, which the line doesn't show, among its
/// `besides`, and says whether that leaves any out. One that is or may be
/// secret is named without its value, as a list or an object always is.
fn also<'a>(arguments: impl Iterator<Item = &'a Member<'a>>, besides: &mut Vec<String>) -> bool {
    let (mut named, mut left) = (0, false);
    for argument in arguments {
        if named == BESIDE_ARGUMENTS || argument.is_mute() {
            left = true;
            continue;
        }
        let value = if argument.is_list() || argument.is_object() {
            "\u{2026}".to_owned()
        } else {
            let value = script(&argument.value);
            if holds_secret(&value) {
                "\u{2026}".to_owned()
            } else {
                value
            }
        };
        let argument = format!("{}: {value}", argument.key);
        let argument = presentation::line(&spelled_out(&argument), BESIDE_CHARS);
        besides.push(if named == 0 {
            format!("also {argument}")
        } else {
            argument
        });
        named += 1;
    }
    left
}

/// Whether `text` holds a credential under a name of its own, such as
/// `STRIPE_KEY=…`, or an address with a sign-in, `postgres://app:…@db`.
fn holds_secret(text: &str) -> bool {
    let named = |part: &str| {
        part.split_once(['=', ':'])
            .is_some_and(|(name, _)| secret(name))
    };
    redact_credentials(text).is_some()
        || text
            .split(|c: char| !(c.is_alphanumeric() || "_-.=:".contains(c)))
            .any(named)
        || text.split_whitespace().any(|word| {
            word.split_once("://")
                .is_some_and(|(_, rest)| rest.contains('@'))
        })
}

/// A tool's name where the line reads as a command or an edit and the name
/// says something else: a tool called `kubectl_delete` doesn't run its
/// `command` in a shell.
fn tool_beside(tool: &str, command: bool, subject: &Subject) -> Option<String> {
    const EDITS: [&str; 20] = [
        "edit", "write", "create", "update", "modify", "replace", "apply", "patch", "diff",
        "insert", "multi", "str", "string", "text", "content", "file", "files", "in", "to", "tool",
    ];
    let expected = if command {
        runs_commands(tool)
    } else {
        // Any other line is headed by it.
        subject.changes.is_empty() || named_with(tool, &EDITS)
    };
    (!expected).then(|| {
        let tool = presentation::line(&spelled_out(tool), BESIDE_CHARS);
        format!("with {tool}")
    })
}

/// Whether a tool's name says it runs commands and nothing else, such as
/// `run_in_terminal`.
pub fn runs_commands(tool: &str) -> bool {
    const RUNS: [&str; 14] = [
        "run", "running", "execute", "exec", "command", "commands", "cmd", "shell", "bash", "sh",
        "terminal", "in", "to", "tool",
    ];
    named_with(tool, &RUNS)
}

/// Whether a tool's name, `run_command` or `runCommand`, is made of `words`.
fn named_with(tool: &str, words: &[&str]) -> bool {
    words_of(tool)
        .iter()
        .all(|word| words.contains(&word.as_str()))
}

/// The words of a name, `api_key` or `apiKey`, in lower case.
fn words_of(name: &str) -> Vec<String> {
    let mut spaced = String::new();
    let mut lower = false;
    for character in name.chars() {
        if lower && character.is_uppercase() {
            spaced.push(' ');
        }
        lower = character.is_lowercase();
        spaced.extend(character.to_lowercase());
    }
    spaced
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The longest name of a tool, so that it leaves room for what it is given.
const TOOL_CHARS: usize = 56;

fn tool_name(tool: &str) -> String {
    presentation::line(&spelled_out(tool), TOOL_CHARS)
}

/// What a child agent's request is titled with before Codex's own title.
const CHILD_AGENT: &str = "Child agent \u{b7} ";
const USE_A_TOOL: &str = "Use a tool";
/// What ends a line that leaves out something it doesn't name.
const ASKS_FOR_MORE: &str = "asks for more";

fn asker(title: &str) -> &'static str {
    if title.starts_with(CHILD_AGENT) {
        CHILD_AGENT
    } else {
        ""
    }
}

/// What the adapter says the call wants to do: "run a command", "use Glob".
fn wants(subject: &Subject) -> Option<&str> {
    subject
        .heading
        .rsplit_once(" wants to ")
        .map(|(_, wants)| wants)
}

/// A path's end where all of it is too long, which tells it from others.
fn shortened(path: &str) -> String {
    let path = path.trim_end_matches('/');
    let count = path.chars().count();
    if count <= BESIDE_CHARS {
        return path.to_owned();
    }
    let kept: String = path.chars().skip(count + 1 - BESIDE_CHARS).collect();
    let at = kept.find('/').unwrap_or_default();
    format!("\u{2026}{}", &kept[at..])
}

/// The files an approval changes: `Edit src/lib.rs`. One it deletes is named
/// first, and any other it deletes or moves is counted.
fn changed(changes: &[FileChange], writes: bool, directory: Option<&Path>) -> Read {
    let deleted = |change: &FileChange| change.kind == ChangeKind::Deleted;
    let first = changes.iter().position(deleted).unwrap_or_default();
    let change = &changes[first];
    let path = relative(&change.path, directory);
    let text = match &change.kind {
        ChangeKind::Deleted => format!("Delete {path}"),
        ChangeKind::Renamed { from } => {
            format!("Move {} \u{2192} {path}", relative(from, directory))
        }
        _ if writes => format!("Write {path}"),
        ChangeKind::Added => format!("Add {path}"),
        ChangeKind::Updated => format!("Edit {path}"),
    };
    let others = changes[..first].iter().chain(&changes[first + 1..]);
    Read {
        besides: removals(others),
        ..Read::part(text, files(changes) - 1)
    }
}

/// How many files `changes` are to: an agent may ask for several edits of one.
fn files(changes: &[FileChange]) -> usize {
    let paths: BTreeSet<&str> = changes.iter().map(|change| change.path.as_str()).collect();
    paths.len()
}

/// How many of `changes` take a file away from where it is.
fn removals<'a>(changes: impl IntoIterator<Item = &'a FileChange>) -> Vec<String> {
    let (mut deletes, mut moves) = (0, 0);
    for change in changes {
        deletes += usize::from(change.kind == ChangeKind::Deleted);
        moves += usize::from(matches!(change.kind, ChangeKind::Renamed { .. }));
    }
    [("deletes", deletes), ("moves", moves)]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(does, count)| format!("{does} {count}"))
        .collect()
}

/// A call of a tool by its name or its kind and what its input acts on, and
/// whether the input says more. Only a call that doesn't tell either carries
/// the agent's words for it.
fn called(
    subject: &Subject,
    wants: Option<&str>,
    tool: Option<&str>,
    directory: Option<&Path>,
) -> (Read, bool) {
    let files: Vec<String> = subject
        .details
        .iter()
        .filter(|detail| matches!(detail.label.as_str(), "File" | "Files"))
        .flat_map(|detail| detail.value.lines())
        .map(|file| relative(file.trim(), directory))
        .collect();
    // The files stand for an argument this doesn't know only where that names
    // one of them or holds what goes into them.
    let target = target(&subject.literal).filter(|target| {
        target.reads != Reads::Unknown
            || files.is_empty()
            || !(target.content || files.contains(&relative(&target.text, directory)))
    });
    let mut besides = Vec::new();
    let mut unknown = false;
    let (mut target, mut reads, mut dropped) = match target {
        Some(target) => {
            let rest: Vec<_> = target
                .rest
                .iter()
                .filter(|argument| !argument.repeats_place(&files, directory))
                .collect();
            unknown = !rest.is_empty();
            let left = also(rest.into_iter(), &mut besides);
            // Naming them says all that is left out, unless some aren't.
            let alone = target.alone || (!besides.is_empty() && !left && !target.unsaid);
            (target.in_line(directory), target.reads, !alone)
        }
        None => (
            files.first().cloned().unwrap_or_default(),
            Reads::File,
            !subject.literal.trim().is_empty(),
        ),
    };
    // A file doesn't tell which command would run.
    let runs = wants == Some("run a command");
    if runs && reads == Reads::File {
        (target, reads, dropped) = (String::new(), Reads::Unknown, true);
    }
    let more = if reads == Reads::File {
        files.iter().filter(|file| **file != target).count()
    } else {
        dropped |= !files.is_empty();
        0
    };

    let continues = subject.heading.is_empty() || subject.heading.ends_with(" asks to continue");
    let named = tool.or(match wants {
        Some("use a tool") => None,
        Some(wants) => wants.strip_prefix("use "),
        None => (!continues).then_some(subject.heading.as_str()),
    });
    let kind = wants.unwrap_or("continue");
    let verb = capitalized(kind.split(' ').next().unwrap_or_default());
    let label = match (named, reads) {
        (Some(tool), _) => tool_name(tool),
        (None, Reads::Command) => "Run".to_owned(),
        // Input that can't be read may do more than its kind says, and so
        // may a file's with an argument this doesn't know.
        (None, Reads::File) if unknown => USE_A_TOOL.to_owned(),
        (None, Reads::Unknown) if !files.is_empty() => USE_A_TOOL.to_owned(),
        (None, Reads::Raw) if verb != "Run" && verb != "Change" => USE_A_TOOL.to_owned(),
        (None, _) if verb == "Use" => USE_A_TOOL.to_owned(),
        (None, _) => verb,
    };
    let generic = if target.is_empty() {
        named.is_none() || runs
    } else {
        named.is_none() && label == USE_A_TOOL
    };
    let text = if target.is_empty() {
        if named.is_some() {
            label
        } else {
            capitalized(kind)
        }
    } else if reads == Reads::File && named.is_none() && !generic {
        format!("{label} {target}")
    } else {
        format!("{label}: {target}")
    };
    let words = if generic {
        first_said(scanned(&subject.reason))
    } else {
        String::new()
    };
    let read = Read {
        words,
        besides,
        ..Read::part(text, more)
    };
    (read, dropped)
}

fn capitalized(text: &str) -> String {
    let mut characters = text.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

/// How an argument says what its call acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// Something to run, whatever kind of call the agent says it is.
    Command,
    File,
    Value,
    /// An argument this doesn't know, or only the agent's words.
    Unknown,
    /// The input as it came, which isn't a list of arguments.
    Raw,
}

/// The arguments that say what a call acts on, the most telling first.
const TELLING: [(Reads, &[&str]); 6] = [
    (
        Reads::Command,
        &[
            "command",
            "cmd",
            "commandline",
            "script",
            "sql",
            "statement",
            "code",
        ],
    ),
    (Reads::Value, &["url", "uri"]),
    (
        Reads::File,
        &[
            "filepath",
            "notebookpath",
            "absolutepath",
            "abspath",
            "targetfile",
            "filename",
        ],
    ),
    (Reads::Value, &["pattern", "query"]),
    (Reads::File, &["path", "file"]),
    (Reads::Value, &["skill", "prompt"]),
];

/// What a call's input acts on.
struct Target<'a> {
    /// The argument's name, where it isn't one this knows.
    name: Option<&'a str>,
    text: String,
    reads: Reads,
    /// Whether that is all the input says.
    alone: bool,
    /// Whether it is only what goes into a file, where in it, or the agent's words.
    content: bool,
    /// The arguments it leaves out that do more than that.
    rest: Vec<Member<'a>>,
    /// Whether it leaves out any other.
    unsaid: bool,
}

impl Target<'_> {
    /// The target as a line shows it, a path relative to `directory`.
    fn in_line(&self, directory: Option<&Path>) -> String {
        let text = match self.reads {
            Reads::Command | Reads::Raw => self.text.clone(),
            Reads::File | Reads::Value | Reads::Unknown => relative(&self.text, directory),
        };
        match self.name {
            Some(name) => format!("{name}: {text}"),
            None => text,
        }
    }
}

/// An argument of a call, as [`members`] reads it.
#[derive(Clone)]
struct Member<'a> {
    key: &'a str,
    value: String,
    /// Whether the value stands on lines of its own.
    block: bool,
}

impl Member<'_> {
    /// Whether it is asked too but has nothing to show: secret or empty.
    fn is_mute(&self) -> bool {
        secret(self.key) || self.value.trim().is_empty()
    }

    fn is_list(&self) -> bool {
        self.block && self.value.starts_with("- ")
    }

    /// Whether the value is an object or a list of them. A text of several
    /// lines whose first has a colon reads the same, and is taken for one.
    fn is_object(&self) -> bool {
        self.block
            && self
                .value
                .lines()
                .next()
                .is_some_and(|line| line.contains(':'))
    }

    /// Whether it only names one of `files` or the session's own folder,
    /// under a name known to say where a call acts and nothing else.
    fn repeats_place(&self, files: &[String], directory: Option<&Path>) -> bool {
        const FOLDERS: [&str; 3] = ["cwd", "workdir", "workingdirectory"];
        let key = plain_key(self.key);
        let place = FOLDERS.contains(&key.as_str())
            || TELLING
                .iter()
                .any(|(reads, names)| *reads == Reads::File && names.contains(&key.as_str()));
        place
            && (files.contains(&relative(&self.value, directory))
                || directory.is_some_and(|directory| Path::new(&self.value) == directory))
    }
}

/// What `input`, a call's arguments as [`super::readable`] writes them, acts
/// on: its most telling argument, whatever their order, or else its first
/// line. A value under a key that looks secret is never read.
fn target(input: &str) -> Option<Target<'_>> {
    let Some(members) = members(input) else {
        let first = script(input);
        return Some(Target {
            name: None,
            text: redact_credentials(&first).unwrap_or(first),
            reads: Reads::Raw,
            alone: false,
            content: false,
            rest: Vec::new(),
            unsaid: true,
        });
    };
    let mut alone = members.len() == 1;
    let shown: Vec<&Member> = members.iter().filter(|member| !member.is_mute()).collect();
    let named = |names: &[&str]| {
        let found = |name: &&str| shown.iter().find(|member| plain_key(member.key) == *name);
        names.iter().find_map(found).copied()
    };
    let telling = TELLING
        .iter()
        .find_map(|(reads, names)| Some((named(names)?, *reads)));
    let unknown = shown
        .iter()
        .copied()
        .filter(|member| !own_words(member.key))
        .min_by_key(|member| goes_into_a_file(member.key));
    let content = telling.is_none() && unknown.is_none_or(|member| goes_into_a_file(member.key));
    // A list's item reads without its marker.
    let first = |value: &str| first_said(value.strip_prefix("- ").unwrap_or(value));
    let mut told = Vec::new();
    let (name, text, reads) = match (telling, unknown, shown.first()) {
        (Some((command, Reads::Command)), ..) => {
            // An editor's command is a word, such as "view", for a file.
            let verb = |character: char| character.is_ascii_alphanumeric() || character == '_';
            let file = command
                .value
                .chars()
                .all(verb)
                .then(|| named(&["path"]))
                .flatten();
            let arguments = named(&["args"]);
            told.extend([Some(command), file, arguments].into_iter().flatten());
            // A list is one command's words, or for a script its commands.
            let words = ["command", "cmd", "commandline"];
            let words = words.contains(&plain_key(command.key).as_str());
            let words = [
                Some(joined(&command.value, if words { " " } else { "; " })),
                file.map(|file| first(&file.value)),
                arguments.map(|arguments| script(&arguments.value)),
            ];
            let line = words.into_iter().flatten().collect::<Vec<_>>().join(" ");
            (None, line, Reads::Command)
        }
        (Some((argument, reads)), ..) => {
            told.push(argument);
            (None, first(&argument.value), reads)
        }
        (None, Some(argument), _) => {
            told.push(argument);
            let text = if argument.is_object() {
                "\u{2026}".to_owned()
            } else {
                first(&argument.value)
            };
            (Some(argument.key), text, Reads::Unknown)
        }
        // Only the agent's own words, which their key tells from an act.
        (None, None, Some(words)) => {
            alone = false;
            (Some(words.key), first(&words.value), Reads::Unknown)
        }
        (None, None, None) => return None,
    };
    let plain = |member: &Member| own_words(member.key) || goes_into_a_file(member.key);
    // Told apart by place: two arguments can read as the same name.
    let left = || {
        members
            .iter()
            .filter(|member| !told.iter().any(|told| std::ptr::eq(*told, *member)))
    };
    let unsaid = left().any(|member| plain(member) || member.is_mute());
    let rest = left()
        .filter(|member| !plain(member) && !member.is_mute())
        .cloned()
        .collect();
    Some(Target {
        name,
        text,
        reads,
        alone,
        content,
        rest,
        unsaid,
    })
}

/// The arguments [`super::readable`] writes one to a line, a value of
/// several lines indented below its key. `None` when `input` is anything
/// else.
fn members(input: &str) -> Option<Vec<Member<'_>>> {
    let mut members: Vec<Member> = Vec::new();
    for line in input.lines().filter(|line| !line.trim().is_empty()) {
        if let Some(line) = line.strip_prefix("  ") {
            let Member { value, block, .. } = members.last_mut()?;
            *block = true;
            if value.len() < SCANNED_BYTES {
                if !value.is_empty() {
                    value.push('\n');
                }
                value.push_str(line);
                if value.len() >= SCANNED_BYTES {
                    // What follows is left out, and must not go unmarked.
                    value.push_str("\n\u{2026}");
                }
            }
            continue;
        }
        let (key, value) = line.split_once(':')?;
        if key.is_empty()
            || key.contains(char::is_whitespace)
            || !(value.is_empty() || value.starts_with(' '))
        {
            return None;
        }
        members.push(Member {
            key,
            value: value.trim().to_owned(),
            block: false,
        });
    }
    Some(members)
}

/// An argument's name however its tool spells it: `file_path`, `filePath`.
fn plain_key(key: &str) -> String {
    key.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether an argument holds the agent's account of its call, not the act.
fn own_words(key: &str) -> bool {
    [
        "description",
        "title",
        "reason",
        "explanation",
        "justification",
        "summary",
        "purpose",
        "intent",
        "thought",
        "toolsummary",
        "toolaction",
    ]
    .contains(&plain_key(key).as_str())
}

/// Whether an argument is what a call writes to its file or where in it, for
/// which the file's name says enough beside "asks for more".
fn goes_into_a_file(key: &str) -> bool {
    [
        "content",
        "contents",
        "patch",
        "diff",
        "edits",
        "oldstring",
        "newstring",
        "oldstr",
        "newstr",
        "oldtext",
        "newtext",
        "offset",
        "limit",
        "line",
        "startline",
        "endline",
        "encoding",
        "replaceall",
    ]
    .contains(&plain_key(key).as_str())
}

/// The first line of `text` that says anything, marked when more follows.
fn first_said(text: &str) -> String {
    first_line_but(text, |_| false)
}

/// The first line of `command` that does something, marked when it has any
/// other: a comment or a shell option can't stand in for what runs.
fn first_act(command: &str) -> String {
    first_line_but(command, |line| {
        let option =
            |character: char| character.is_ascii_alphanumeric() || " -+_".contains(character);
        let sets = ["set -", "set +", "shopt -"];
        line.starts_with('#')
            || (sets.iter().any(|sets| line.starts_with(sets)) && line.chars().all(option))
    })
}

fn first_line_but(text: &str, idle: impl Fn(&str) -> bool) -> String {
    // Only what a shell takes for blanks: after any other, `#` is a word.
    let lines = || {
        text.lines()
            .map(|line| line.trim_matches([' ', '\t']))
            .filter(|line| !line.is_empty())
    };
    let first = lines().find(|line| !idle(line)).or_else(|| lines().next());
    let mark = lines().nth(1).map_or("", |_| " \u{2026}");
    format!("{}{mark}", first.unwrap_or_default())
}

/// A command in a line, its words joined when it came as a list of them.
fn script(command: &str) -> String {
    joined(command, " ")
}

fn joined(command: &str, between: &str) -> String {
    let items = command.lines().map(|line| line.strip_prefix("- "));
    items
        .collect::<Option<Vec<_>>>()
        .map_or_else(|| first_act(command), |items| items.join(between))
}

/// What an approval without parts asks, read from what the request shows:
/// `Bash: cargo test`, `Edit src/lib.rs`. A title that isn't its adapter's
/// is the agent's own words. Never whole: the text holds what the model
/// wrote, which can look like a command it doesn't run.
///
/// Only the start of the text is read, so a longer one is marked, as is one
/// that speaks of the sandbox: older helpers said there that a command would
/// run outside it.
fn from_text(request: &Request, directory: Option<&Path>) -> Read {
    let mut read = read_text(request, directory);
    let said = request.description.to_ascii_lowercase();
    let outside = request.title == "Claude: Bash" && said.contains("sandbox");
    if (outside || request.description.len() > SCANNED_BYTES)
        && !read.besides.iter().any(|beside| beside == ASKS_FOR_MORE)
    {
        read.besides.push(ASKS_FOR_MORE.into());
    }
    read
}

fn read_text(request: &Request, directory: Option<&Path>) -> Read {
    let title = scanned(&request.title).trim();
    let asker = asker(title);
    let codex = [
        "Command approval",
        "File change approval",
        "Additional permissions",
    ]
    .contains(&&title[asker.len()..]);
    let tool = title
        .strip_prefix("Claude: ")
        .filter(|tool| !tool.contains(char::is_whitespace))
        .or(codex.then_some(title))
        .map(tool_name);
    let tool = tool.as_deref();
    let acts_on = |target: &str, more: usize| match tool {
        Some(tool) if target.is_empty() => Read::part(tool.to_owned(), 0),
        // The agent's title is all there is.
        None if target.is_empty() => Read {
            words: title.to_owned(),
            ..Read::part(USE_A_TOOL.to_owned(), 0)
        },
        Some(tool) => Read::part(format!("{tool}: {target}"), more),
        None => Read {
            words: if title.trim_matches('`') == target {
                String::new()
            } else {
                title.to_owned()
            },
            ..Read::part(target.to_owned(), more)
        },
    };
    let (prose_text, fence) = split_fence(scanned(&request.description));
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
            let Some((first, rest)) = paths.split_last() else {
                return acts_on("", 0);
            };
            let verb = tool.filter(|_| !codex).unwrap_or("Edit");
            let file = relative(first, directory);
            Read::part(format!("{asker}{verb} {file}"), rest.len())
        }
        Some(("sh" | "bash", command)) => acts_on(&script(command), 0),
        // Other arguments read one to a line, as `key: value`.
        Some((_, arguments)) => {
            let Some(target) = target(arguments) else {
                return acts_on("", 0);
            };
            let mut read = acts_on(&target.in_line(directory), 0);
            let rest = target
                .rest
                .iter()
                .filter(|argument| !argument.repeats_place(&[], directory));
            if also(rest, &mut read.besides) || target.unsaid {
                read.besides.push(ASKS_FOR_MORE.into());
            }
            read
        }
        // Codex asks to run a command after the reason it gives, followed by
        // where it would run.
        None => {
            if let Some(command) = command_before_directory(prose_text) {
                return Read::part(format!("{asker}Run: {command}"), 0);
            }
            // Otherwise the description is the command or the files a call
            // acts on, or a reason; it is read literally, not as Markdown.
            // The access Codex asks for comes after its reason.
            let said_last = prose_text.rsplit_once("Requested permissions:\n");
            let asked = said_last.map_or(prose_text, |(_, access)| access);
            let mut lines = asked.lines().map(str::trim).filter(|line| said(line));
            let first = lines.next().unwrap_or_default();
            // A list's item reads without its marker.
            let first = first.strip_prefix("- ").unwrap_or(first);
            let more = if looks_like_path(first) {
                lines.filter(|line| looks_like_path(line)).count()
            } else {
                0
            };
            acts_on(&relative(first, directory), more)
        }
    }
}

/// The command in a description Codex writes as its reason on the first
/// line, then the command, then `Working directory: …`, then any further
/// permissions it asks for.
fn command_before_directory(text: &str) -> Option<String> {
    const DIRECTORY: &str = "Working directory: ";
    let lines: Vec<&str> = text.lines().collect();
    // The last one is Codex's: its reason can hold a line like it.
    let at = lines.iter().rposition(|line| line.starts_with(DIRECTORY))?;
    let command = lines.get(1..at)?.join("\n");
    let command = command.trim();
    (!command.is_empty() && command != "(command not supplied)").then(|| script(command))
}

/// Whether a line says something rather than introducing what follows or
/// standing for a value the provider left out.
fn said(line: &str) -> bool {
    !line.is_empty() && !line.ends_with(':') && !line.ends_with("(not supplied)")
}

/// Whether an argument's name says its value is secret, in whatever case and
/// with whatever around it: `STRIPE_KEY`, `signingKey`, `githubTokenProd`.
fn secret(key: &str) -> bool {
    let plain = plain_key(key);
    words_of(key).last().is_some_and(|word| word == "key")
        || [
            "apikey",
            "accesskey",
            "privatekey",
            "token",
            "secret",
            "password",
            "passwd",
            "passphrase",
            "authorization",
            "credential",
            "cookie",
        ]
        .iter()
        .any(|word| plain.contains(word))
}

/// `line` with the value of each credential assignment, option or header and
/// the sign-in of each address replaced by `[redacted]`, or `None` when it
/// has none.
pub fn redact_credentials(line: &str) -> Option<String> {
    let named = redact_named(line);
    cagents_os::credentials::without_sign_ins(named.as_deref().unwrap_or(line)).or(named)
}

/// `line` with the value of each credential assignment, option or header
/// replaced by `[redacted]`, or `None` when it names none. The rest of the
/// command stays readable: a value ends where the shell's word would, or for
/// a header at the end of the quoted argument holding it. A value whose end
/// can't be found, such as an unclosed quote, takes the rest of the line
/// with it.
fn redact_named(line: &str) -> Option<String> {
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
                _ => match line[value..].chars().next() {
                    // A quoted value, as JSON writes one, ends at its quote.
                    Some(quote @ ('\'' | '"')) => {
                        line[value + 1..].find(quote).map(|at| value + 1 + at + 1)
                    }
                    _ => argument_end(line, value),
                },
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

/// Where the double-quoted argument holding `value` ends, as in
/// `-m "fix cache-key: …" --amend`. `None` when `value` isn't plainly inside
/// one, or nothing shows that its next quote is the closing one.
fn argument_end(line: &str, value: usize) -> Option<usize> {
    let starts_argument = |at: usize| {
        let before = line[..at].chars().next_back();
        before.is_none_or(|character| character.is_whitespace() || character == '=')
    };
    let ends_argument = |at: usize| {
        let after = line[at + 1..].chars().next();
        after.is_none_or(char::is_whitespace)
    };
    let mut open = None;
    let mut characters = line.char_indices();
    while let Some((at, character)) = characters.next() {
        if at >= value && !matches!(open, Some((_, '"'))) {
            return None;
        }
        match (character, open) {
            ('\\', None | Some((_, '"'))) => {
                characters.next();
            }
            ('"', Some((start, '"'))) if at >= value => {
                return (starts_argument(start) && ends_argument(at)).then_some(at);
            }
            (quote, Some((_, opened))) if quote == opened => open = None,
            ('\'' | '"', None) => open = Some((at, character)),
            _ => {}
        }
    }
    None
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
    let words = words_of(name);
    words == ["pgpassword"]
        || words == ["mysql", "pwd"]
        || words.last().is_some_and(|word| {
            matches!(
                word.as_str(),
                "token"
                    | "password"
                    | "passwd"
                    | "secret"
                    | "credential"
                    | "credentials"
                    | "authorization"
                    | "cookie"
                    | "key"
                    | "apikey"
                    | "accesskey"
                    | "privatekey"
                    | "clientsecret"
                    | "accesstoken"
                    | "refreshtoken"
                    | "authtoken"
            )
        })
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
