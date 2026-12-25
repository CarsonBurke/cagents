//! Reads a provider's own transcript file, line by line, for what points at
//! pull requests. The provider writes it as the conversation goes, so one
//! reader covers history from before the daemon started, conversations whose
//! helper predates this reader, and subagents, without the provider adapter
//! or its Store taking part. Only the fields that name commands, tool calls
//! and prose are read; everything else in a line is ignored.

use crate::process::shell_quote;
use crate::pull_request_signals::{self, Reference, Relation, Signal};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    path::{Path, PathBuf},
};

#[cfg(test)]
mod tests;

/// Calls still waiting for their results. A transcript whose calls never
/// complete cannot grow this without bound.
const PENDING: usize = 512;
/// How long after its start a Codex thread forked from another may still be
/// writing out what it copied from it.
const COPYING_MS: u64 = 5_000;
/// What opens the harness's note that a background task ended.
const NOTIFICATION: &str = "<task-notification>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Claude,
    Codex,
}

/// One signal, and what produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub signal: Signal,
    /// A subagent rather than the conversation itself produced it.
    pub by_subagent: bool,
    pub origin: Origin,
}

impl Found {
    /// Where a conversation started in `from` did this, when only that says
    /// which repository or branch it means.
    pub fn place(&self, from: &Path) -> Option<PathBuf> {
        let went = match &self.signal.reference {
            Reference::CurrentBranch { directory } => directory,
            Reference::Number(_)
            | Reference::Branch {
                repository: None, ..
            } => &self.signal.directory,
            Reference::Branch {
                repository: Some(_),
                ..
            }
            | Reference::PullRequest(_)
            | Reference::Issue(_)
            | Reference::Bare { .. } => return None,
        };
        Some(self.origin.place(from, went.as_deref()))
    }
}

/// When and where a signal's work was done, as far as the transcript says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Origin {
    pub at_unix_ms: Option<u64>,
    /// The working directory of the command or edit.
    pub directory: Option<String>,
    /// The files an edit changed, by name in the directory its signal points
    /// at. None for anything else, such as a commit.
    pub files: Vec<String>,
}

impl Origin {
    /// Where a command started here, else where the conversation was, `from`,
    /// did its work: where it `went` from there, if anywhere.
    pub fn place(&self, from: &Path, went: Option<&str>) -> PathBuf {
        let place = [self.directory.as_deref(), went]
            .into_iter()
            .flatten()
            .fold(from.to_owned(), |place, next| place.join(from_home(next)));
        super::conversations::normalize(&place)
    }
}

/// `path` with the `~` it starts with, if any, as the shell reads it.
fn from_home(path: &str) -> PathBuf {
    path.strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .and_then(|rest| {
            let home = directories::BaseDirs::new()?;
            Some(home.home_dir().join(rest.trim_start_matches('/')))
        })
        .unwrap_or_else(|| path.into())
}

/// What a call or line points at, and the files it edited there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pointer {
    pub signal: Signal,
    pub files: Vec<String>,
}

impl From<Signal> for Pointer {
    fn from(signal: Signal) -> Self {
        Self {
            signal,
            files: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
enum Call {
    Shell {
        script: String,
    },
    /// A command that went on in the background, and what it did only if a
    /// later notification says that it worked.
    Background {
        script: String,
    },
    /// Files to edit, which it does only if its result says so.
    Edit {
        paths: Vec<String>,
    },
    /// A delegated agent: its result is its report, read as prose.
    Agent,
    Tool {
        name: String,
        input: String,
    },
}

impl Call {
    /// Whether its result can show that something was done to a pull
    /// request, rather than only name one.
    fn may_be_work(&self) -> bool {
        match self {
            Call::Shell { script } | Call::Background { script } => {
                script.contains("git") || script.contains("gh")
            }
            Call::Edit { paths } => !paths.is_empty(),
            Call::Agent => false,
            Call::Tool { name, .. } => name.to_ascii_lowercase().contains("pull"),
        }
    }
}

/// What the first line of a Codex thread's file says about all of it.
#[derive(Debug, Default)]
struct Thread {
    directory: Option<String>,
    /// The thread that started this one, when it is a subagent's.
    parent: Option<String>,
    /// When it was forked from another thread. Codex copies that thread's
    /// calls into the new file, stamped with this moment.
    forked_at_unix_ms: Option<u64>,
}

/// One transcript file's reading state between lines.
#[derive(Debug)]
pub(super) struct Reader {
    format: Format,
    /// Every line of this file is a subagent's.
    subagent: bool,
    /// Read what was done and pass over what was only said.
    work_only: bool,
    /// Unanswered calls, each with the directory it was made in.
    pending: HashMap<String, (Call, Option<String>)>,
    thread: Option<Thread>,
    threads: BTreeSet<String>,
}

impl Reader {
    pub fn new(format: Format, subagent: bool) -> Self {
        Self {
            format,
            subagent,
            work_only: false,
            pending: HashMap::new(),
            thread: None,
            threads: BTreeSet::new(),
        }
    }

    /// A reader of what a conversation did, for reading whole histories:
    /// it takes no prose, and skips lines that cannot hold work without
    /// parsing them. Give it a Codex file's first line even when the
    /// reading starts further on.
    pub fn work_only(format: Format, subagent: bool) -> Self {
        Self {
            work_only: true,
            ..Self::new(format, subagent)
        }
    }

    /// Whether every call read so far has its result, so a new reader that
    /// starts at the next line would find the same as this one.
    pub fn settled(&self) -> bool {
        self.pending.is_empty()
    }

    /// The Codex threads this one started or directed since last asked. A
    /// subagent also reports to the thread that started it, which is not one.
    pub fn take_threads(&mut self) -> BTreeSet<String> {
        let mut threads = std::mem::take(&mut self.threads);
        if let Some(parent) = self.thread.as_ref().and_then(|own| own.parent.as_ref()) {
            threads.remove(parent);
        }
        threads
    }

    pub fn line(&mut self, line: &[u8], out: &mut Vec<Found>) {
        if self.work_only && !self.may_be_work(line) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        match self.format {
            Format::Claude => self.claude(&value, out),
            Format::Codex => self.codex(&value, out),
        }
    }

    /// Whether `line` may hold work, from its bytes alone. Most of a
    /// transcript is output and prose, which this passes over an order of
    /// magnitude faster than parsing does.
    fn may_be_work(&self, line: &[u8]) -> bool {
        let has = |text: &str| memchr::memmem::find(line, text.as_bytes()).is_some();
        let answers = || self.pending.keys().any(|id| has(id));
        match self.format {
            Format::Claude => {
                has(r#""tool_use""#)
                    || ((has(r#""tool_result""#) || has(NOTIFICATION)) && answers())
            }
            Format::Codex if has(r#""item_completed""#) => {
                (has(r#""CommandExecution""#) && (has("git") || has("gh")))
                    || (has(r#""McpToolCall""#) && has("pull"))
                    || has(r#""FileChange""#)
                    || has(r#""SubAgentActivity""#)
                    || has(r#""CollabAgentToolCall""#)
            }
            Format::Codex => {
                has(r#""function_call""#)
                    || has(r#""local_shell_call""#)
                    || (has(r#""custom_tool_call""#) && has("apply_patch"))
                    || (has(r#"call_output""#) && answers())
                    || (self.thread.is_none() && has(r#""session_meta""#))
            }
        }
    }

    /// What `text` points at, when what was said is read.
    fn said(&self, text: &str) -> Vec<Signal> {
        if self.work_only {
            Vec::new()
        } else {
            prose(text)
        }
    }

    /// What a shell command did or, when what was said is read too, points
    /// at. `output` is `None` when it is not in the transcript.
    fn ran(&self, script: &str, output: Option<&str>, succeeded: Option<bool>) -> Vec<Signal> {
        let mut signals = match output {
            Some(output) => pull_request_signals::work(script, output, succeeded),
            None => pull_request_signals::unseen_work(script, succeeded),
        };
        if !self.work_only {
            // A commit points at no pull request.
            signals.retain(|signal| signal.relation != Relation::Edited);
        }
        signals
    }

    fn remember(&mut self, id: &str, call: Call, directory: Option<&str>) {
        if id.is_empty() || (self.work_only && !call.may_be_work()) {
            return;
        }
        if self.pending.len() >= PENDING {
            // Calls this old will not be answered.
            self.pending.clear();
        }
        self.pending
            .insert(id.to_owned(), (call, directory.map(str::to_owned)));
    }

    /// What the call `id` points at now that it has its result, and the
    /// directory it was made in.
    fn settle(
        &mut self,
        id: &str,
        output: &str,
        succeeded: Option<bool>,
    ) -> (Vec<Pointer>, Option<String>) {
        let Some((call, directory)) = self.pending.remove(id) else {
            return (Vec::new(), None);
        };
        let signals = match call {
            Call::Edit { paths } => {
                // Codex doesn't always say how its patch command exited.
                let edited = succeeded.unwrap_or_else(|| output.contains("Success. Updated"));
                let edits = if edited {
                    edits(paths.iter().map(String::as_str))
                } else {
                    Vec::new()
                };
                return (edits, directory);
            }
            Call::Shell { script } => self.ran(&script, Some(output), succeeded),
            Call::Background { script } => self.ran(&script, None, succeeded),
            Call::Agent => pull_request_signals::prose(output),
            Call::Tool { name, input } => {
                pull_request_signals::tool(&name, &input, output, succeeded)
            }
        };
        (pointers(signals), directory)
    }

    /// The command `id` was let go on in the background, so its result only
    /// says that it started. One that may do work is waited for; what
    /// another points at is known already.
    fn moved_to_background(&mut self, id: &str) -> (Vec<Pointer>, Option<String>) {
        let Some((Call::Shell { script }, directory)) = self.pending.remove(id) else {
            return (Vec::new(), None);
        };
        let works = self
            .ran(&script, None, Some(true))
            .iter()
            .any(|signal| signal.relation.worked_on());
        if works {
            self.pending
                .insert(id.to_owned(), (Call::Background { script }, directory));
            return (Vec::new(), None);
        }
        (pointers(self.ran(&script, None, None)), directory)
    }

    /// Background commands that ended, as the harness tells the model in
    /// `text`.
    fn notified(&mut self, text: &str, line: &mut Line<'_>) {
        for notification in text.split(NOTIFICATION).skip(1) {
            // What a command or an agent printed comes after these.
            let field = |open: &str, close: &str| {
                let (_, rest) = notification.split_once(open)?;
                Some(rest.split_once(close)?.0.trim())
            };
            let (Some(id), Some(status)) = (
                field("<tool-use-id>", "</tool-use-id>"),
                field("<status>", "</status>"),
            ) else {
                continue;
            };
            if matches!(self.pending.get(id), Some((Call::Background { .. }, _))) {
                let (signals, directory) = self.settle(id, "", Some(status == "completed"));
                line.found(signals, directory.as_deref());
            }
        }
    }

    fn claude(&mut self, value: &Value, out: &mut Vec<Found>) {
        // Harness context, skill bodies and compaction summaries are not
        // anything the user or an agent said.
        if value["isMeta"] == true || value["isCompactSummary"] == true {
            return;
        }
        // Copied from the conversation this one was forked from.
        if self.work_only && !value["forkedFrom"].is_null() {
            return;
        }
        let mut line = Line {
            at_unix_ms: stamp(value),
            by_subagent: self.subagent || value["isSidechain"] == true,
            out,
        };
        let directory = value["cwd"].as_str();
        let steered = crate::agent::claude::queued_prompt(value);
        let content = steered.unwrap_or(&value["message"]["content"]);
        match value["type"].as_str() {
            Some("attachment") if steered.is_none() => {
                // A notification that arrived while the model was at work.
                if let Some(text) = value["attachment"]["prompt"].as_str() {
                    self.notified(text, &mut line);
                }
            }
            Some("user" | "attachment") => {
                if let Some(text) = content.as_str() {
                    self.notified(text, &mut line);
                    line.found(self.said(text), directory);
                }
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or("");
                            self.notified(text, &mut line);
                            line.found(self.said(text), directory);
                        }
                        Some("tool_result") => {
                            let output = block_text(&block["content"]);
                            let failed = block["is_error"] == true;
                            let id = block["tool_use_id"].as_str().unwrap_or("");
                            // What a chat only points at is the same however
                            // the command ends, and a subagent that is done
                            // before it isn't told.
                            let (signals, directory) = if self.work_only
                                && !failed
                                && (value["toolUseResult"]["backgroundTaskId"].is_string()
                                    || goes_on(&output))
                            {
                                self.moved_to_background(id)
                            } else {
                                self.settle(id, &output, Some(!failed))
                            };
                            line.found(signals, directory.as_deref());
                        }
                        _ => {}
                    }
                }
            }
            Some("assistant") => {
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            line.found(self.said(block["text"].as_str().unwrap_or("")), directory);
                        }
                        Some("tool_use") => {
                            let id = block["id"].as_str().unwrap_or("");
                            let input = &block["input"];
                            match block["name"].as_str().unwrap_or("") {
                                "Bash" => {
                                    if let Some(script) = input["command"].as_str() {
                                        let script = script.to_owned();
                                        self.remember(id, Call::Shell { script }, directory);
                                    }
                                }
                                "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                                    let path = input["file_path"]
                                        .as_str()
                                        .or_else(|| input["notebook_path"].as_str());
                                    let paths = path.into_iter().map(str::to_owned).collect();
                                    self.remember(id, Call::Edit { paths }, directory);
                                }
                                "Agent" | "Task" => {
                                    // What it was asked to do names pull
                                    // requests the conversation pointed it at.
                                    let prompt = input["prompt"].as_str().unwrap_or("");
                                    line.found(self.said(prompt), directory);
                                    self.remember(id, Call::Agent, directory);
                                }
                                // Reads and searches name files, not work.
                                "Read" | "Grep" | "Glob" | "LS" | "TodoWrite" | "WebSearch" => {}
                                name => self.remember(
                                    id,
                                    Call::Tool {
                                        name: name.to_owned(),
                                        input: input.to_string(),
                                    },
                                    directory,
                                ),
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, value: &Value, out: &mut Vec<Found>) {
        let payload = &value["payload"];
        let at_unix_ms = stamp(value);
        if value["type"] == "session_meta" {
            // Only the first is this thread's; the rest are copied.
            self.thread.get_or_insert_with(|| Thread {
                directory: payload["cwd"].as_str().map(str::to_owned),
                parent: payload["parent_thread_id"].as_str().map(str::to_owned),
                forked_at_unix_ms: at_unix_ms.filter(|_| payload["forked_from_id"].is_string()),
            });
            return;
        }
        if self.work_only && self.copied(at_unix_ms) {
            return;
        }
        let mut line = Line {
            at_unix_ms,
            by_subagent: self.subagent,
            out,
        };
        if value["type"] == "event_msg" && payload["type"] == "item_completed" {
            self.codex_item(&payload["item"], &mut line);
            return;
        }
        if value["type"] != "response_item" {
            return;
        }
        let directory = self
            .thread
            .as_ref()
            .and_then(|thread| thread.directory.clone());
        let directory = directory.as_deref();
        match payload["type"].as_str() {
            Some("message") => {
                let role = payload["role"].as_str();
                if matches!(role, Some("user" | "assistant")) {
                    for block in payload["content"].as_array().into_iter().flatten() {
                        let text = block["text"].as_str().unwrap_or("");
                        // Codex records its environment and instruction files
                        // as user messages.
                        if role == Some("user")
                            && (text.trim_start().starts_with('<')
                                || text.starts_with("# AGENTS.md"))
                        {
                            continue;
                        }
                        line.found(self.said(text), directory);
                    }
                }
            }
            Some("function_call") => {
                let id = payload["call_id"].as_str().unwrap_or("");
                let name = payload["name"].as_str().unwrap_or("");
                let arguments = payload["arguments"].as_str().unwrap_or("");
                let parsed = serde_json::from_str::<Value>(arguments).unwrap_or(Value::Null);
                match name {
                    "apply_patch" => {
                        let patch = parsed["input"].as_str().unwrap_or("");
                        self.remember(id, patches(patch), directory);
                    }
                    _ => match codex_call(&parsed) {
                        Some(script) => self.remember(id, Call::Shell { script }, directory),
                        None => self.remember(
                            id,
                            Call::Tool {
                                name: name.to_owned(),
                                input: arguments.to_owned(),
                            },
                            directory,
                        ),
                    },
                }
            }
            Some("local_shell_call") => {
                let id = payload["call_id"].as_str().unwrap_or("");
                if let Some(script) = codex_call(&payload["action"]) {
                    self.remember(id, Call::Shell { script }, directory);
                }
            }
            Some("custom_tool_call") if payload["name"] == "apply_patch" => {
                let id = payload["call_id"].as_str().unwrap_or("");
                let patch = payload["input"].as_str().unwrap_or("");
                self.remember(id, patches(patch), directory);
            }
            Some(
                "function_call_output" | "local_shell_call_output" | "custom_tool_call_output",
            ) => {
                let id = payload["call_id"].as_str().unwrap_or("");
                let (output, succeeded) = codex_output(&payload["output"]);
                let (signals, directory) = self.settle(id, &output, succeeded);
                line.found(signals, directory.as_deref());
            }
            _ => {}
        }
    }

    /// An item Codex completed. Current versions have the model write
    /// scripts that run commands and edit files, and record what those did
    /// here only.
    fn codex_item(&mut self, item: &Value, line: &mut Line<'_>) {
        let directory = item["cwd"]
            .as_str()
            .map(|cwd| cwd.strip_prefix("file://").unwrap_or(cwd));
        match item["type"].as_str() {
            Some("CommandExecution") => {
                if let Some(script) = codex_script(&item["command"], directory) {
                    let output = item["aggregated_output"].as_str().unwrap_or("");
                    let succeeded = item["exit_code"].as_i64().map(|code| code == 0);
                    line.found(self.ran(&script, Some(output), succeeded), directory);
                }
            }
            Some("FileChange") if item["status"] == "completed" => {
                let paths = item["changes"].as_object().into_iter().flatten();
                let directory = self
                    .thread
                    .as_ref()
                    .and_then(|thread| thread.directory.as_deref());
                line.found(edits(paths.map(|(path, _)| path.as_str())), directory);
            }
            Some("McpToolCall") => {
                let name = item["tool"].as_str().unwrap_or("");
                let output = block_text(&item["result"]["content"]);
                let succeeded = match item["status"].as_str() {
                    Some("completed") => Some(true),
                    Some("failed") => Some(false),
                    _ => None,
                };
                let input = item["arguments"].to_string();
                let signals = pull_request_signals::tool(name, &input, &output, succeeded);
                line.found(signals, directory);
            }
            Some("SubAgentActivity") => {
                self.threads
                    .extend(item["agent_thread_id"].as_str().map(str::to_owned));
            }
            Some("CollabAgentToolCall") => {
                let threads = item["receiver_thread_ids"].as_array().into_iter().flatten();
                self.threads
                    .extend(threads.filter_map(|thread| Some(thread.as_str()?.to_owned())));
            }
            _ => {}
        }
    }

    /// Whether a line stamped `at_unix_ms` was copied from the thread this
    /// one was forked from.
    fn copied(&self, at_unix_ms: Option<u64>) -> bool {
        self.thread
            .as_ref()
            .and_then(|thread| thread.forked_at_unix_ms)
            .is_some_and(|forked| at_unix_ms.is_none_or(|at| at < forked + COPYING_MS))
    }
}

/// What the signals of one transcript line have in common.
struct Line<'a> {
    at_unix_ms: Option<u64>,
    by_subagent: bool,
    out: &'a mut Vec<Found>,
}

impl Line<'_> {
    fn found(
        &mut self,
        pointers: impl IntoIterator<Item = impl Into<Pointer>>,
        directory: Option<&str>,
    ) {
        for pointer in pointers {
            let Pointer { signal, files } = pointer.into();
            self.out.push(Found {
                signal,
                by_subagent: self.by_subagent,
                origin: Origin {
                    at_unix_ms: self.at_unix_ms,
                    directory: directory.map(str::to_owned),
                    files,
                },
            });
        }
    }
}

/// Whether Claude's result for a command says that it goes on in the
/// background. A subagent's transcript has only this text to tell by.
fn goes_on(output: &str) -> bool {
    output.starts_with("Command running in background with ID: ")
        || (output.starts_with("Command did not complete within its ")
            && output.contains(" moved to the background"))
}

/// When a line was written.
fn stamp(value: &Value) -> Option<u64> {
    let at = value["timestamp"].as_str()?.parse::<jiff::Timestamp>();
    u64::try_from(at.ok()?.as_millisecond()).ok()
}

/// Prose with harness framing removed: slash-command wrappers carry no one's
/// words, and system reminders are the harness's.
pub(super) fn prose(text: &str) -> Vec<Signal> {
    let trimmed = text.trim_start();
    if trimmed.starts_with("<command-")
        || trimmed.starts_with("<local-command")
        || trimmed.starts_with(NOTIFICATION)
    {
        return Vec::new();
    }
    if !text.contains("<system-reminder>") {
        return pull_request_signals::prose(text);
    }
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<system-reminder>") {
        kept.push_str(&rest[..start]);
        rest = match rest[start..].find("</system-reminder>") {
            Some(end) => &rest[start + end + "</system-reminder>".len()..],
            None => "",
        };
    }
    kept.push_str(rest);
    pull_request_signals::prose(&kept)
}

fn block_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `signals`, none of them an edit's.
pub(super) fn pointers(signals: Vec<Signal>) -> Vec<Pointer> {
    signals.into_iter().map(Pointer::from).collect()
}

/// Files edited at `paths` point at whatever branches their directories have
/// checked out, each directory once.
pub(super) fn edits<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<Pointer> {
    let mut directories = BTreeMap::<Option<String>, Vec<String>>::new();
    for path in paths.into_iter().map(Path::new) {
        let Some(directory) = path.parent().and_then(Path::to_str) else {
            continue;
        };
        let directory = (!directory.is_empty()).then(|| directory.to_owned());
        let name = path.file_name().and_then(OsStr::to_str);
        directories
            .entry(directory)
            .or_default()
            .extend(name.map(str::to_owned));
    }
    directories
        .into_iter()
        .map(|(directory, files)| Pointer {
            signal: Signal {
                reference: Reference::CurrentBranch { directory },
                relation: Relation::Edited,
                directory: None,
            },
            files,
        })
        .collect()
}

/// The files a Codex patch changes.
fn patched(patch: &str) -> impl Iterator<Item = &str> {
    patch.lines().filter_map(|line| {
        ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
            .map(str::trim)
    })
}

/// Applying a Codex patch.
fn patches(patch: &str) -> Call {
    Call::Edit {
        paths: patched(patch).map(str::to_owned).collect(),
    }
}

/// The shell text of a Codex command call's arguments.
fn codex_call(arguments: &Value) -> Option<String> {
    let command = match &arguments["command"] {
        Value::String(_) | Value::Array(_) => &arguments["command"],
        _ => &arguments["cmd"],
    };
    let directory = arguments["workdir"]
        .as_str()
        .or_else(|| arguments["working_directory"].as_str());
    codex_script(command, directory)
}

/// The shell text of a Codex command, in the directory it ran in.
fn codex_script(command: &Value, directory: Option<&str>) -> Option<String> {
    let script = match command {
        Value::String(script) => script.clone(),
        Value::Array(words) => {
            let words = words
                .iter()
                .map(|word| word.as_str().unwrap_or(""))
                .collect::<Vec<_>>();
            match words.as_slice() {
                [shell, flag, script, ..]
                    if matches!(
                        shell.rsplit('/').next(),
                        Some("bash" | "sh" | "zsh" | "dash")
                    ) && flag.starts_with('-')
                        && flag.ends_with('c') =>
                {
                    (*script).to_owned()
                }
                words => words
                    .iter()
                    .map(|word| shell_quote(word))
                    .collect::<Vec<_>>()
                    .join(" "),
            }
        }
        _ => return None,
    };
    Some(match directory {
        Some(directory) => format!("cd {} && {script}", shell_quote(directory)),
        None => script,
    })
}

/// A Codex call's output text and whether it succeeded: structured as
/// `{"output", "metadata": {"exit_code"}}`, or text led by `Exit code: N`.
fn codex_output(output: &Value) -> (String, Option<bool>) {
    let text = match output {
        Value::String(text) => text.clone(),
        Value::Object(_) => output["content"].as_str().unwrap_or("").to_owned(),
        _ => String::new(),
    };
    if let Ok(structured) = serde_json::from_str::<Value>(&text)
        && let Some(body) = structured["output"].as_str()
    {
        let succeeded = structured["metadata"]["exit_code"]
            .as_i64()
            .map(|code| code == 0);
        return (body.to_owned(), succeeded);
    }
    let code = text.lines().take(3).find_map(|line| {
        line.strip_prefix("Exit code: ")
            .or_else(|| line.strip_prefix("Process exited with code "))
            .and_then(|code| code.trim().parse::<i64>().ok())
    });
    (text, code.map(|code| code == 0))
}
