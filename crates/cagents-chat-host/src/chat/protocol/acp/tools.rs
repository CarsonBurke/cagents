//! ACP tool calls as transcript steps.
//!
//! An agent reports a call with `tool_call` and then revises it with sparse
//! `tool_call_update`s, each naming only the fields that changed, and a
//! permission request carries one more such update. The adapter keeps each
//! call's merged state so that every revision can be shown whole, and so
//! that an update that arrives before the call it revises, or a late copy of
//! the call itself, cannot take a finished step back to running.
use crate::chat::{ChangeKind, CommandAction, FileChange, ItemContent, ToolStatus};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

/// The same bound the OMP and Codex adapters put on the calls they keep, so
/// a long session does not carry the arguments of every call it ever made.
pub(super) const MAX_CALLS: usize = 128;
/// A step's output is shown whole up to this; past it, its start is kept
/// with a note, since every revision of a call resends all of it.
const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_DIFFS: usize = 64;

/// Why the adapter is ending a group of calls.
#[derive(Clone, Copy)]
pub(super) enum CallEnd {
    ParentReplied,
    Stopped,
    Forgotten,
}

#[derive(Debug, Clone, Copy, Default)]
enum CallState {
    #[default]
    Unreported,
    Known(ToolStatus),
    /// No live work was observed when the parent replied. A later live
    /// provider update can still identify a child tool from that turn.
    ParentReplied,
}

impl CallState {
    fn status(self) -> ToolStatus {
        match self {
            Self::Unreported => ToolStatus::Running,
            Self::Known(status) => status,
            Self::ParentReplied => ToolStatus::Stopped,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Call {
    title: String,
    /// The tool's own name, which Antigravity sends beside its title.
    name: String,
    kind: String,
    state: CallState,
    /// Text the call produced, from its `content` blocks.
    output: Option<String>,
    /// A form answer recorded by the client, independent of provider content.
    question_record: Option<String>,
    looked_up_question: bool,
    diffs: Option<Vec<FileChange>>,
    locations: Vec<String>,
    input: Value,
    raw_output: Value,
    /// The agent has reported it running, not only waiting to run.
    started: bool,
    /// The agent went on while it ran: it runs in the background.
    background: bool,
    /// The reader refused it, so it will not run, whatever the agent
    /// later reports of it.
    declined: bool,
}

#[derive(Default)]
pub(super) struct Calls {
    calls: HashMap<String, Call>,
    order: VecDeque<String>,
    /// Calls the reader can still answer, which must retain their transcript.
    requests: HashSet<String>,
    /// Calls with a live start observation and no later stop or approval.
    confirmed_work: usize,
    evicted: bool,
}

impl Calls {
    pub fn contains(&self, id: &str) -> bool {
        self.calls.contains_key(id)
    }

    pub fn needs_question_title(&self, id: &str) -> bool {
        self.calls
            .get(id)
            .is_none_or(|call| call.title.is_empty() && call.name.is_empty())
    }

    pub fn waiting(&mut self, id: &str, open: bool) {
        if open {
            self.requests.insert(id.to_owned());
            // This call needs a new start observation after the request.
            // An earlier run of it cannot prove execution after release.
            if let Some(call) = self.calls.get_mut(id) {
                self.confirmed_work -= usize::from(call.working());
                call.started = false;
            }
        } else {
            self.requests.remove(id);
        }
    }

    pub fn has_requests(&self) -> bool {
        !self.requests.is_empty()
    }

    /// Merges a `tool_call`, a `tool_call_update` or a permission request's
    /// `toolCall` into what is known of the call, and returns the step to
    /// show for it. Historic child frames and approval cards supply content
    /// without establishing that a tool is executing now.
    pub fn merge(
        &mut self,
        observe_start: bool,
        update: &Value,
        questions: Option<(&super::antigravity_records::Records, &str)>,
    ) -> Option<(String, ItemContent)> {
        let id = update["toolCallId"].as_str().filter(|id| !id.is_empty())?;
        let new = !self.contains(id);
        if new {
            if self.order.len() >= MAX_CALLS {
                self.evict_one();
            }
            self.order.push_back(id.to_owned());
        }
        let call = self.calls.entry(id.to_owned()).or_default();
        if let Some(title) = update["title"].as_str() {
            call.title = title.to_owned();
        }
        if let Some(name) = update["name"].as_str() {
            call.name = name.to_owned();
        }
        if let Some(kind) = update["kind"].as_str() {
            call.kind = kind.to_owned();
        }
        if let Some(reported) = update["status"].as_str() {
            let before = usize::from(call.working());
            let correct_parent_reply = observe_start
                && !call.declined
                && reported != "pending"
                && matches!(call.state, CallState::ParentReplied);
            // Keep provider outcomes and explicit stops terminal. A live
            // start or result can replace an inferred stop at parent reply.
            if let Some(status) = status(reported)
                && (call.state.status().is_live() || correct_parent_reply)
            {
                call.state = CallState::Known(status);
                call.started |=
                    observe_start && reported == "in_progress" && !self.requests.contains(id);
            }
            self.confirmed_work = self.confirmed_work - before + usize::from(call.working());
        }
        if let Some(content) = update["content"].as_array() {
            let (output, diffs) = contents(content);
            call.output = Some(output);
            call.diffs = (!diffs.is_empty()).then_some(diffs);
        }
        if let Some(locations) = update["locations"].as_array() {
            call.locations = locations
                .iter()
                .filter_map(|location| location["path"].as_str())
                .take(MAX_DIFFS)
                .map(str::to_owned)
                .collect();
        }
        if !update["rawInput"].is_null() {
            call.input = update["rawInput"].clone();
        }
        if !update["rawOutput"].is_null() {
            call.raw_output = update["rawOutput"].clone();
        }
        let notice = update["sessionUpdate"].as_str();
        if !call.looked_up_question
            && (call.is_question()
                || (call.name.is_empty()
                    && matches!(notice, Some("tool_call" | "tool_call_update")))
                || (new && notice == Some("tool_call_update")))
            && let Some((records, session)) = questions
        {
            if call.question_record.is_none() {
                call.question_record = records.load(session, id);
                if call.question_record.is_some() && call.name.is_empty() {
                    call.name = "ask_question".to_owned();
                }
            }
            call.looked_up_question = true;
        }
        Some((format!("tool:{id}"), call.content()))
    }

    fn evict_one(&mut self) {
        let mut candidates = self
            .order
            .iter()
            .enumerate()
            .filter(|(_, id)| !self.requests.contains(*id));
        let Some((index, _)) = candidates
            .clone()
            .find(|(_, id)| !self.calls[*id].working())
            .or_else(|| candidates.next())
        else {
            return;
        };
        let oldest = self.order.remove(index).unwrap();
        let call = self.calls.remove(&oldest).unwrap();
        self.confirmed_work -= usize::from(call.working());
        self.evicted = true;
    }

    /// Keeps what the reader answered to the call `id`'s question as its
    /// output, unless the agent reported output of its own, and returns the
    /// step to show for it.
    pub fn answered(
        &mut self,
        id: &str,
        answer: String,
        questions: Option<(&super::antigravity_records::Records, &str)>,
    ) -> Option<(String, ItemContent)> {
        let call = self.calls.get_mut(id)?;
        if call.question_record.is_some()
            || call
                .output
                .as_ref()
                .is_some_and(|output| !output.is_empty())
        {
            return None;
        }
        if call.is_question()
            && let Some((records, session)) = questions
        {
            let answer = bounded(answer);
            records.save(session, id, &answer);
            call.question_record = Some(answer);
        } else {
            call.output = Some(answer);
        }
        Some((format!("tool:{id}"), call.content()))
    }

    /// Marks every command still running as running in the background, as
    /// it is once the agent goes on without waiting for it: it writes, or
    /// reports the usage of a model response that ended after the command
    /// started. Agents report a step's calls together after its usage, so
    /// calls made side by side are not taken for background ones. Such a
    /// command is still shown running, with its time: it is.
    pub fn background_running(&mut self) {
        for id in &self.order {
            let Some(call) = self.calls.get_mut(id) else {
                continue;
            };
            if call.kind == "execute"
                && call.started
                && !call.background
                && call.state.status() == ToolStatus::Running
            {
                call.background = true;
            }
        }
    }

    /// Notes that the reader refused `id`.
    pub fn declined(&mut self, id: &str) {
        if let Some(call) = self.calls.get_mut(id) {
            self.confirmed_work -= usize::from(call.working());
            call.declined = true;
        }
    }

    /// A live start notification, neither a pending tool nor the card that
    /// asks permission to run it, establishes current work.
    pub fn has_confirmed_work(&self) -> bool {
        self.confirmed_work > 0
    }

    /// Whether something is still running and all of it runs in the
    /// background. A call the reader refused is not running, though an
    /// agent may never say that it ended.
    pub fn only_background_live(&self) -> bool {
        let mut live = self
            .calls
            .values()
            .filter(|call| !call.declined && call.state.status().is_live())
            .peekable();
        live.peek().is_some() && live.all(|call| call.background)
    }

    /// Whether a call the agent waits on is still running: one that is
    /// neither in the background nor refused. A model response begins
    /// once none is.
    pub fn foreground_live(&self) -> bool {
        self.calls
            .values()
            .any(|call| !call.declined && !call.background && call.state.status().is_live())
    }

    /// A fresh request proves that a call we stopped at parent settlement
    /// is still active. A provider result or a reader's refusal stands.
    pub fn reopen_request(&mut self, id: &str) -> Option<(String, ItemContent)> {
        let call = self.calls.get_mut(id)?;
        if !matches!(call.state, CallState::ParentReplied) || call.declined {
            return None;
        }
        call.started = false;
        call.state = CallState::Known(ToolStatus::Running);
        Some((format!("tool:{id}"), call.content()))
    }

    pub fn settle_request(
        &mut self,
        id: &str,
        status: ToolStatus,
    ) -> Option<(String, ItemContent)> {
        let call = self.calls.get_mut(id)?;
        let before = usize::from(call.working());
        let content = call.settle(CallState::Known(status))?;
        self.confirmed_work = self.confirmed_work - before + usize::from(call.working());
        Some((format!("tool:{id}"), content))
    }

    /// Ends every call still running, as a turn's end does: whatever it was
    /// doing stopped with the turn.
    pub fn stop_running(&mut self) -> Vec<(String, ItemContent)> {
        self.settle_running(CallEnd::Stopped)
    }

    /// Settle retained steps when the adapter can no longer observe them.
    pub fn settle_running(&mut self, end: CallEnd) -> Vec<(String, ItemContent)> {
        let state = match end {
            CallEnd::ParentReplied => CallState::ParentReplied,
            CallEnd::Stopped => CallState::Known(ToolStatus::Stopped),
            CallEnd::Forgotten => CallState::Known(ToolStatus::Ended),
        };
        let mut stopped = Vec::new();
        for id in &self.order {
            let Some(call) = self.calls.get_mut(id) else {
                continue;
            };
            let before = usize::from(call.working());
            if let Some(content) = call.settle(state) {
                self.confirmed_work = self.confirmed_work - before + usize::from(call.working());
                stopped.push((format!("tool:{id}"), content));
            }
        }
        stopped
    }

    /// What the reader is asked to approve: the command, or the files, or
    /// failing those the agent's own title.
    pub fn summary(&self, id: &str) -> String {
        let Some(call) = self.calls.get(id) else {
            return String::new();
        };
        if let Some(diffs) = &call.diffs {
            return diffs
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>()
                .join("\n");
        }
        if call.kind == "execute"
            && let Some(command) = command_line(&call.input)
        {
            return command;
        }
        call.locations.join("\n")
    }

    pub fn title(&self, id: &str) -> Option<&str> {
        self.calls
            .get(id)
            .map(|call| call.title.as_str())
            .filter(|title| !title.is_empty())
    }

    /// Evidence from the latest version of each call. Missing older calls
    /// could hide contrary evidence.
    pub fn evidence(&self) -> Option<impl Iterator<Item = String> + '_> {
        (!self.evicted).then(|| {
            self.calls.values().flat_map(|call| {
                let paths = call
                    .locations
                    .iter()
                    .map(String::as_str)
                    .chain(call.diffs.iter().flatten().map(|diff| diff.path.as_str()));
                evidence_from(&call.input, &call.kind, &call.title, paths)
            })
        })
    }
}

impl Call {
    fn working(&self) -> bool {
        self.started && self.state.status() == ToolStatus::Running && !self.declined
    }

    fn settle(&mut self, state: CallState) -> Option<ItemContent> {
        if !self.state.status().is_live() && !matches!(self.state, CallState::ParentReplied) {
            return None;
        }
        let changed = self.state.status().is_live() || self.state.status() != state.status();
        self.state = state;
        changed.then(|| self.content())
    }

    fn is_question(&self) -> bool {
        self.name == "ask_question" || self.title == "Run ask_question"
    }

    fn content(&self) -> ItemContent {
        let status = self.state.status();
        if let Some(diffs) = &self.diffs {
            return ItemContent::Changes {
                changes: diffs.clone(),
                status,
            };
        }
        let output = self
            .question_record
            .as_ref()
            .or(self.output.as_ref())
            .filter(|output| !output.is_empty())
            .cloned()
            .unwrap_or_else(|| raw_output(&self.raw_output));
        let action = match self.kind.as_str() {
            "execute" => Some(CommandAction::Run),
            "read" => Some(CommandAction::Read),
            "search" => Some(CommandAction::Search),
            _ => None,
        };
        match action {
            Some(action) => {
                let command = match action {
                    CommandAction::Run => command_line(&self.input),
                    _ => None,
                }
                .unwrap_or_else(|| self.title.clone());
                let label = match action {
                    // A read is labelled by what it read.
                    CommandAction::Read => self
                        .locations
                        .first()
                        .cloned()
                        .unwrap_or_else(|| self.title.clone()),
                    // The agent's title for a command is its own summary of
                    // it, worth showing only when it says something the
                    // command line does not.
                    _ if self.title == command => String::new(),
                    _ => self.title.clone(),
                };
                ItemContent::Command {
                    label,
                    command,
                    working_directory: self.input["cwd"].as_str().unwrap_or_default().to_owned(),
                    action,
                    status,
                    exit_code: exit_code(&self.raw_output),
                    duration_ms: None,
                    output: match action {
                        CommandAction::Run => super::super::terminal_output::display(output),
                        _ => output,
                    },
                }
            }
            None => ItemContent::Tool {
                name: if self.title.is_empty() || self.placeholder_title() {
                    // A tool named only "Run ask_question" is known by its
                    // name, which says what it does without the verb.
                    if self.name.is_empty() {
                        "Tool".to_owned()
                    } else {
                        self.name.clone()
                    }
                } else {
                    self.title.clone()
                },
                input: if self.input.is_null() {
                    String::new()
                } else {
                    serde_json::to_string_pretty(&self.input).unwrap_or_default()
                },
                output,
                status,
            },
        }
    }
}

impl Call {
    /// Whether the title says no more than that the tool runs, as
    /// Antigravity's "Run ask_question" does.
    fn placeholder_title(&self) -> bool {
        !self.name.is_empty()
            && self
                .title
                .strip_prefix("Run ")
                .is_some_and(|named| named == self.name)
    }
}

fn status(status: &str) -> Option<ToolStatus> {
    match status {
        "pending" | "in_progress" => Some(ToolStatus::Running),
        "completed" => Some(ToolStatus::Succeeded),
        "failed" => Some(ToolStatus::Failed),
        _ => None,
    }
}

/// A tool call's `content`: its text output and the file changes it made.
/// A `terminal` block names a terminal the client would have had to create,
/// which cagents never advertises, so it has nothing to show.
fn contents(blocks: &[Value]) -> (String, Vec<FileChange>) {
    let mut output = String::new();
    let mut diffs = Vec::new();
    // Every diff of a call shares the bound on its output.
    let mut budget = MAX_OUTPUT;
    for block in blocks {
        match block["type"].as_str() {
            Some("content") => {
                if let Some(text) = block_text(&block["content"]) {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(text);
                }
            }
            Some("diff") if diffs.len() < MAX_DIFFS => {
                if let Some(mut change) = diff(block) {
                    let shown = change.diff.len().min(budget);
                    if shown < change.diff.len() {
                        change.diff = bounded_to(change.diff, shown);
                    }
                    budget -= shown;
                    diffs.push(change);
                }
            }
            _ => {}
        }
    }
    (bounded(output), diffs)
}

/// The text a content block shows, for the kinds that carry any.
pub(super) fn block_text(block: &Value) -> Option<&str> {
    match block["type"].as_str()? {
        "text" => block["text"].as_str(),
        "resource" => block["resource"]["text"].as_str(),
        "resource_link" => block["uri"].as_str(),
        _ => None,
    }
}

fn diff(block: &Value) -> Option<FileChange> {
    let path = block["path"].as_str().filter(|path| !path.is_empty())?;
    let after = block["newText"].as_str()?;
    let before = block["oldText"].as_str();
    let kind = match before {
        None => ChangeKind::Added,
        Some(_) if after.is_empty() => ChangeKind::Deleted,
        Some(_) => ChangeKind::Updated,
    };
    Some(FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.to_owned(),
        kind,
        diff: super::super::claude_edits::unified(before.unwrap_or_default(), after, ""),
    })
}

/// What a call names that a prompt asking for it may name too: its command,
/// as Antigravity's `CommandLine` or another agent's `command`, and the files
/// it reads or changes, by path and by name.
pub(super) fn evidence(update: &Value) -> Vec<String> {
    let locations = update["locations"].as_array().into_iter().flatten();
    let diffs = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "diff");
    evidence_from(
        &update["rawInput"],
        update["kind"].as_str().unwrap_or_default(),
        update["title"].as_str().unwrap_or_default(),
        locations
            .chain(diffs)
            .filter_map(|entry| entry["path"].as_str()),
    )
}

fn evidence_from<'a>(
    input: &Value,
    kind: &str,
    title: &str,
    paths: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    // The display title can describe a different command than the tool ran.
    // Use it only if the arguments don't supply a command line.
    let mut named: Vec<String> = input["CommandLine"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| command_line(input).filter(|text| !text.trim().is_empty()))
        .or_else(|| (kind == "execute").then(|| title.to_owned()))
        .into_iter()
        .collect();
    for path in paths {
        named.push(path.to_owned());
        if let Some(name) = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
        {
            named.push(name.to_owned());
        }
    }
    named.retain(|text| !text.trim().is_empty());
    named.dedup();
    named
}

fn command_line(input: &Value) -> Option<String> {
    match &input["command"] {
        Value::String(command) => Some(command.clone()),
        Value::Array(argv) => {
            let words = argv.iter().filter_map(Value::as_str).collect::<Vec<_>>();
            let mut line = words.join(" ");
            if let Some(arguments) = input["args"].as_array() {
                for argument in arguments.iter().filter_map(Value::as_str) {
                    line.push(' ');
                    line.push_str(argument);
                }
            }
            (!line.is_empty()).then_some(line)
        }
        _ => None,
    }
}

fn raw_output(raw: &Value) -> String {
    let text = match raw {
        Value::Null => return String::new(),
        Value::String(text) => text.clone(),
        _ => ["output", "stdout", "content", "result"]
            .iter()
            .find_map(|key| raw[*key].as_str().map(str::to_owned))
            .unwrap_or_else(|| serde_json::to_string_pretty(raw).unwrap_or_default()),
    };
    bounded(text)
}

fn exit_code(raw: &Value) -> Option<i32> {
    ["exitCode", "exit_code"]
        .iter()
        .find_map(|key| raw[*key].as_i64())
        .and_then(|code| i32::try_from(code).ok())
}

fn bounded(text: String) -> String {
    bounded_to(text, MAX_OUTPUT)
}

/// `text`, cut to its first `limit` bytes with a note when it is longer.
fn bounded_to(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[Output truncated]");
    }
    text
}
