//! ACP tool calls as transcript steps.
//!
//! An agent reports a call with `tool_call` and then revises it with sparse
//! `tool_call_update`s, each naming only the fields that changed, and a
//! permission request carries one more such update. The adapter keeps each
//! call's merged state so that every revision can be shown whole, and so
//! that an update that arrives before the call it revises, or a late copy of
//! the call itself, cannot take a finished step back to running.
use super::super::change_description;
use super::super::spill::{Bodies, Body};
use crate::agent::background::{Task, Tasks};
use crate::chat::{self, ChangeKind, CommandAction, FileChange, ItemContent, ToolStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// The same bound the OMP and Codex adapters put on the calls they keep, so
/// a long session does not carry the arguments of every call it ever made.
pub(super) const MAX_CALLS: usize = 128;
/// A step's output is shown whole up to this; past it, its start is kept
/// with a note, since every revision of a call resends all of it.
const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_DIFFS: usize = 64;
/// The largest file that is read to see whether a diff is about its text.
const MAX_COMPARED: u64 = 4 * 1024 * 1024;
/// The most of what an agent says about a call that its request repeats.
const MAX_REASON: usize = 4 * 1024;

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CallBody {
    /// Text the call produced, from its `content` blocks.
    output: Option<String>,
    /// A form answer recorded by the client, independent of provider content.
    question_record: Option<String>,
    diffs: Option<Vec<FileChange>>,
    /// How many more files the call would change than `diffs` has.
    diffs_left_out: usize,
    /// How many parts of its content have nothing this can show as text.
    unread: usize,
    /// Whether its changes do something to line breaks that no patch shows.
    line_breaks_unseen: bool,
    locations: Vec<String>,
    /// How many more files the call names than `locations` has.
    locations_left_out: usize,
    /// Raw JSON strings for `rawInput` and `rawOutput` (`None` when `Null`) so
    /// bodies serialize through the non-self-describing `postcard` spill cache.
    input_json: Option<String>,
    raw_output_json: Option<String>,
}

impl CallBody {
    fn input_value(&self) -> Value {
        self.input_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or(Value::Null)
    }

    fn raw_output_value(&self) -> Value {
        self.raw_output_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or(Value::Null)
    }

    fn byte_len(&self) -> usize {
        let diffs = self.diffs.as_ref().map_or(0, |diffs| {
            diffs.len() * std::mem::size_of::<FileChange>()
                + diffs
                    .iter()
                    .map(|change| {
                        change.path.len()
                            + match &change.kind {
                                ChangeKind::Renamed { from } => from.len(),
                                _ => 0,
                            }
                    })
                    .sum::<usize>()
        });
        let locations: usize = self.locations.iter().map(String::len).sum();
        std::mem::size_of::<Self>()
            + self.output.as_ref().map_or(0, String::len)
            + self.question_record.as_ref().map_or(0, String::len)
            + self.input_json.as_ref().map_or(0, String::len)
            + self.raw_output_json.as_ref().map_or(0, String::len)
            + diffs
            + locations
    }
}

#[derive(Default)]
struct Call {
    title: String,
    /// The tool's own name, which Antigravity sends beside its title.
    name: String,
    kind: String,
    state: CallState,
    looked_up_question: bool,
    /// The agent has reported it running, not only waiting to run.
    started: bool,
    /// The agent went on while it ran: it runs in the background.
    background: bool,
    /// The reader refused it, so it will not run, whatever the agent
    /// later reports of it.
    declined: bool,
    /// Antigravity's own review said something of it that is a person's to
    /// decide.
    reviewed: bool,
    body: Body<CallBody>,
}

pub(super) struct Calls {
    calls: HashMap<String, Call>,
    order: VecDeque<String>,
    /// Calls the reader can still answer, which must retain their transcript.
    requests: HashSet<String>,
    /// Bounded resident cache + disk spill shared across all live call bodies.
    bodies: Bodies,
    /// Calls with a live start observation and no later stop or approval.
    confirmed_work: usize,
    evicted: bool,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            calls: HashMap::new(),
            order: VecDeque::new(),
            requests: HashSet::new(),
            bodies: Bodies::new("ACP"),
            confirmed_work: 0,
            evicted: false,
        }
    }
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

    /// Whether the request `asked` about the call `id` itself shows every
    /// change it would make, and makes them only to a project's own files in
    /// `folder`: it runs, deletes and replaces nothing, and leaves alone what
    /// tells Git or an agent what to run or to allow. Nothing told of the call
    /// before says otherwise.
    pub fn only_edits_in(&self, id: &str, asked: &Value, folder: &Path) -> bool {
        let Some(known) = self
            .calls
            .get(id)
            .filter(|call| !call.declined && !call.reviewed)
            .and_then(|call| self.bodies.load(&call.body))
        else {
            return false;
        };
        let (Some(content), Ok(real)) =
            (asked["content"].as_array(), std::fs::canonicalize(folder))
        else {
            return false;
        };
        let (_, changes, left_out, unread) = contents(content, Emptied::Unknown);
        let changed = |path: &str| {
            let path = folder.join(path);
            changes.iter().any(|change| Path::new(&change.path) == path)
        };
        let input = known.input_value();
        asked["kind"] == "edit"
            && !changes.is_empty()
            && left_out == 0
            && unread == 0
            && !unseen_line_breaks(content)
            && changes.iter().all(|change| {
                !change.patch_too_large && is_own_file(Path::new(&change.path), &real)
            })
            && content
                .iter()
                .filter(|block| block["type"] == "diff")
                .all(replaces_nothing_unseen)
            && known.locations_left_out == 0
            && known.locations.iter().all(|path| changed(path))
            && asked["locations"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|location| location["path"].as_str().is_some_and(changed))
            && !may_run(&input)
            && names_only(&input, false, &changed)
    }

    /// Whether the request `asked` about the call `id` itself reads or edits
    /// nothing but [guarded files](is_guarded_file) of `folder`, and what is
    /// known of the call runs no command and names no other file.
    pub fn only_guarded_in(&self, id: &str, asked: &Value, folder: &Path) -> bool {
        let Some(known) = self
            .calls
            .get(id)
            .filter(|call| !call.declined && !call.reviewed)
            .and_then(|call| self.bodies.load(&call.body))
        else {
            return false;
        };
        let Ok(real) = std::fs::canonicalize(folder) else {
            return false;
        };
        let guarded = |path: &str| is_guarded_file(Path::new(path), &real);
        let input = known.input_value();
        let content = match &asked["content"] {
            Value::Null => &[][..],
            Value::Array(content) => content,
            _ => return false,
        };
        let (_, changes, left_out, _) = contents(content, Emptied::Unknown);
        matches!(asked["kind"].as_str(), Some("read" | "edit"))
            && asked["locations"].as_array().is_some_and(|locations| {
                !locations.is_empty()
                    && locations
                        .iter()
                        .all(|location| location["path"].as_str().is_some_and(guarded))
            })
            && left_out == 0
            && changes.iter().all(|change| guarded(&change.path))
            && known.locations_left_out == 0
            && known.locations.iter().all(|path| guarded(path))
            && !may_run(&input)
            && names_only(&input, false, &guarded)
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
        let mut body = self.bodies.load(&call.body).unwrap_or_default();
        let mut body_changed = false;
        if let Some(title) = update["title"].as_str() {
            call.title = title.to_owned();
        }
        if let Some(name) = update["name"].as_str() {
            call.name = name.to_owned();
        } else if call.name.is_empty() && call.title == "Run ask_question" {
            // Such a title is all that says which tool it is until the name
            // comes, and it says nothing to a reader.
            call.name = "ask_question".to_owned();
        }
        if let Some(kind) = update["kind"].as_str() {
            call.kind = kind.to_owned();
        }
        call.reviewed |= reviewed(update);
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
            let emptied = if call.kind == "delete" {
                Emptied::Deleted
            } else if !update["sessionUpdate"].is_null()
                && matches!(call.state, CallState::Known(ToolStatus::Succeeded))
            {
                Emptied::Done
            } else {
                Emptied::Unknown
            };
            let (output, diffs, left_out, unread) = contents(content, emptied);
            body.output = Some(output);
            body.diffs = (!diffs.is_empty()).then_some(diffs);
            body.diffs_left_out = left_out;
            body.unread = unread;
            body.line_breaks_unseen = unseen_line_breaks(content);
            body_changed = true;
        }
        if let Some(locations) = update["locations"].as_array() {
            let mut paths = locations
                .iter()
                .filter_map(|location| location["path"].as_str());
            body.locations = paths.by_ref().take(MAX_DIFFS).map(str::to_owned).collect();
            body.locations_left_out = paths.count();
            body_changed = true;
        }
        if !update["rawInput"].is_null() {
            body.input_json = serde_json::to_string(&update["rawInput"]).ok();
            body_changed = true;
        }
        if !update["rawOutput"].is_null() {
            body.raw_output_json = serde_json::to_string(&update["rawOutput"]).ok();
            body_changed = true;
        }
        let notice = update["sessionUpdate"].as_str();
        if !call.looked_up_question
            && (call.is_question()
                || (call.name.is_empty()
                    && matches!(notice, Some("tool_call" | "tool_call_update")))
                || (new && notice == Some("tool_call_update")))
            && let Some((records, session)) = questions
        {
            if body.question_record.is_none() {
                body.question_record = records.load(session, id);
                if body.question_record.is_some() {
                    body_changed = true;
                    if call.name.is_empty() {
                        call.name = "ask_question".to_owned();
                    }
                }
            }
            call.looked_up_question = true;
        }
        if body_changed {
            self.bodies.replace(&mut call.body, &body, body.byte_len());
        }
        Some((format!("tool:{id}"), call.content(&body)))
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
        self.bodies.remove(call.body);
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
        let mut body = self.bodies.load(&call.body).unwrap_or_default();
        if body.question_record.is_some()
            || body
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
            body.question_record = Some(answer);
        } else {
            body.output = Some(answer);
        }
        self.bodies.replace(&mut call.body, &body, body.byte_len());
        Some((format!("tool:{id}"), call.content(&body)))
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

    /// The commands running in the background, oldest first.
    pub fn in_background(&self) -> Tasks {
        Tasks::new(self.order.iter().filter_map(|id| {
            let call = self.calls.get(id).filter(|call| {
                call.background && !call.declined && call.state.status().is_live()
            })?;
            Some(Task::new(Some(format!("tool:{id}")), &call.title, true))
        }))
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
        let body = self.bodies.load(&call.body).unwrap_or_default();
        Some((format!("tool:{id}"), call.content(&body)))
    }

    pub fn settle_request(
        &mut self,
        id: &str,
        status: ToolStatus,
    ) -> Option<(String, ItemContent)> {
        let call = self.calls.get_mut(id)?;
        let before = usize::from(call.working());
        let body = self.bodies.load(&call.body).unwrap_or_default();
        let content = call.settle(CallState::Known(status), &body)?;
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
            let body = self.bodies.load(&call.body).unwrap_or_default();
            if let Some(content) = call.settle(state, &body) {
                self.confirmed_work = self.confirmed_work - before + usize::from(call.working());
                stopped.push((format!("tool:{id}"), content));
            }
        }
        stopped
    }

    /// What a request about call `id` asks, in the parts its card lays out.
    /// `agent` is who asks. An agent sends of a call what it chooses to, so
    /// whatever it leaves unsaid is said to be. `asked` is the call as the
    /// request has it, which this was told of already.
    pub fn subject(&self, id: &str, agent: &str, asked: &Value) -> chat::Subject {
        let mut subject = chat::Subject {
            heading: format!("{agent} asks to continue"),
            ..chat::Subject::default()
        };
        let known = self
            .calls
            .get(id)
            .and_then(|call| Some((call, self.bodies.load(&call.body)?)));
        let Some((call, body)) = known else {
            subject.unshown = format!("{agent} didn\u{2019}t say what it wants to do.");
            return subject;
        };
        let input = body.input_value();
        // An input that is only a command runs it, whatever kind of call the
        // agent says it is.
        let command = (call.kind == "execute" || only_command(&input))
            .then(|| asked_command(&input))
            .flatten();
        let mut said = Vec::new();
        if !call.title.is_empty()
            && !call.placeholder_title()
            && command.as_ref().map(|(line, _)| line.as_str()) != Some(call.title.trim_matches('`'))
        {
            said.push(call.title.as_str());
        }
        // A tool that isn't a shell may do anything with a command.
        if !call.name.is_empty() && (command.is_none() || !chat::runs_commands(&call.name)) {
            subject.detail("Tool", call.name.as_str());
        }
        if let Some(output) = body.output.as_deref().map(str::trim)
            && !output.is_empty()
        {
            said.push(output);
        }
        let said = said.join("\n");
        let cut = said.len() > MAX_REASON;
        subject.reason = bounded_to(said, MAX_REASON);
        // What of the call no part below states, for a person to weigh too.
        let mut unsaid = Vec::new();
        if body.diffs_left_out > 0 {
            unsaid.push(format!(
                "{} more of its changes can\u{2019}t be shown here.",
                body.diffs_left_out
            ));
        } else if body.locations_left_out > 0 {
            unsaid.push(format!(
                "{} more of the files it names can\u{2019}t be shown here.",
                body.locations_left_out
            ));
        }
        if body.unread > 0 {
            unsaid.push(format!(
                "{agent} also sent something that can\u{2019}t be shown here."
            ));
        }
        let mut rest = input.clone();
        if let Some((_, keys)) = &command {
            match rest.as_object_mut() {
                Some(rest) => rest.retain(|key, _| !keys.contains(&key.as_str())),
                // The input is the command itself.
                None => rest = Value::Null,
            }
        }
        if let Some(diffs) = &body.diffs {
            subject.heading = chat::Subject::wants_changes(agent, diffs);
            subject.changes = diffs.clone();
            subject
                .notes
                .extend(change_description::may_replace(diffs).map(str::to_owned));
            if body.line_breaks_unseen {
                subject
                    .notes
                    .push(change_description::LINE_BREAKS_UNSEEN.into());
            }
            // A command may come with the changes it is expected to make.
            subject.literal = command.map(|(line, _)| line).unwrap_or_default();
            subject.detail(
                "Also names",
                other_places(&body.locations, |place| {
                    diffs.iter().any(|change| change.path == place)
                }),
            );
            if draws_all(diffs) && !body.line_breaks_unseen {
                drop_restated_edit(&mut rest, &asked["content"]);
            }
            let (settings, too_long) = beside_patches(rest, diffs);
            subject.detail("Other settings", settings);
            if too_long {
                unsaid.push(format!(
                    "Some of what {agent} sent with it is too long to show here."
                ));
            }
            subject.unshown = unsaid.join(" ");
            return subject;
        }
        if let Some((command, _)) = command {
            subject.heading = format!("{agent} wants to run a command");
            // Everything else it runs with, whatever the agent calls it.
            let folder = ["Cwd", "cwd"]
                .into_iter()
                .find(|key| {
                    rest[*key]
                        .as_str()
                        .is_some_and(|folder| !folder.trim().is_empty())
                })
                .and_then(|key| rest.as_object_mut()?.remove(key))
                .and_then(|folder| folder.as_str().map(str::to_owned));
            subject.detail(
                chat::subject::FOLDER,
                folder.as_deref().unwrap_or("Not stated"),
            );
            subject.detail(
                "Also names",
                other_places(&body.locations, |place| {
                    let mut words = command.split(|character: char| {
                        character.is_whitespace() || "'\"=;|&<>()".contains(character)
                    });
                    folder.as_deref() == Some(place) || words.any(|word| word == place)
                }),
            );
            subject.detail("Other settings", readable(&rest));
            subject.literal = command;
            subject.unshown = unsaid.join(" ");
            return subject;
        }
        let several = body.locations.len() > 1;
        subject.detail(
            if several { "Files" } else { "File" },
            body.locations.join("\n"),
        );
        subject.literal = readable(&input);
        let nothing_said = subject.literal.is_empty() && body.locations.is_empty();
        let (wants, unshown) = match call.kind.as_str() {
            "execute" => (
                "wants to run a command",
                Some("didn\u{2019}t say which command it wants to run."),
            ),
            "edit" => (
                "wants to edit a file",
                Some("didn\u{2019}t say what it will change in the file."),
            ),
            "delete" => (
                "wants to delete a file",
                nothing_said.then_some("didn\u{2019}t say which file it wants to delete."),
            ),
            "move" => (
                "wants to move a file",
                subject
                    .literal
                    .is_empty()
                    .then_some("didn\u{2019}t say where it wants to move the file."),
            ),
            "read" => (
                "wants to read a file",
                nothing_said.then_some("didn\u{2019}t say which file it wants to read."),
            ),
            "search" => (
                "wants to search files",
                nothing_said.then_some("didn\u{2019}t say what it wants to search."),
            ),
            "fetch" => (
                "wants to fetch from the web",
                nothing_said.then_some("didn\u{2019}t say what it wants to fetch."),
            ),
            _ => (
                "wants to use a tool",
                nothing_said.then_some("didn\u{2019}t say what it will do with it."),
            ),
        };
        subject.heading = format!("{agent} {wants}");
        if let Some(unshown) = unshown {
            unsaid.insert(0, format!("{agent} {unshown}"));
        } else if cut && subject.literal.is_empty() {
            // Its own words are then all that says what it would do.
            unsaid.push(format!("{agent} said more than can be shown here."));
        }
        subject.unshown = unsaid.join(" ");
        subject
    }

    /// What the reader is asked to approve as one text, for every surface
    /// that shows a request without its parts: all that `subject` states but
    /// the call's own title, which the request has beside this. It opens with
    /// the command or the files, and ends with the patch of each.
    pub fn summary(&self, id: &str, subject: &chat::Subject) -> String {
        let title = self.title(id).unwrap_or_default();
        let reason = match subject.reason.split_once('\n') {
            Some((first, rest)) if first == title => rest,
            None if subject.reason == title => "",
            _ => subject.reason.as_str(),
        };
        let (files, facts): (Vec<_>, Vec<_>) = subject
            .details
            .iter()
            .partition(|detail| ["File", "Files"].contains(&detail.label.as_str()));
        let mut said: Vec<String> = files.iter().map(|files| files.value.clone()).collect();
        said.push(subject.literal.clone());
        said.push(reason.to_owned());
        said.extend(facts.iter().map(|fact| {
            let between = if fact.value.contains('\n') { "\n" } else { " " };
            format!("{}:{between}{}", fact.label, fact.value)
        }));
        said.extend(subject.notes.iter().cloned());
        said.push(subject.unshown.clone());
        said.retain(|part| !part.trim().is_empty());
        let said = said.join("\n");
        if subject.changes.is_empty() {
            return said;
        }
        change_description::file_change_description(&said, None, &subject.changes)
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
        if self.evicted || self.calls.values().any(|call| call.body.is_unavailable()) {
            return None;
        }
        let mut items = Vec::new();
        for call in self.calls.values() {
            let body = self.bodies.load(&call.body)?;
            let paths = body
                .locations
                .iter()
                .map(String::as_str)
                .chain(body.diffs.iter().flatten().map(|diff| diff.path.as_str()));
            items.extend(evidence_from(
                &body.input_value(),
                &call.kind,
                &call.title,
                paths,
            ));
        }
        Some(items.into_iter())
    }
}

impl Call {
    fn working(&self) -> bool {
        self.started && self.state.status() == ToolStatus::Running && !self.declined
    }

    fn settle(&mut self, state: CallState, body: &CallBody) -> Option<ItemContent> {
        if !self.state.status().is_live() && !matches!(self.state, CallState::ParentReplied) {
            return None;
        }
        let changed = self.state.status().is_live() || self.state.status() != state.status();
        self.state = state;
        changed.then(|| self.content(body))
    }

    fn is_question(&self) -> bool {
        self.name == "ask_question"
    }

    fn content(&self, body: &CallBody) -> ItemContent {
        let status = self.state.status();
        if let Some(diffs) = &body.diffs {
            return ItemContent::Changes {
                changes: diffs.clone(),
                status,
            };
        }
        let input = body.input_value();
        let raw_output_value = body.raw_output_value();
        let output = body
            .question_record
            .as_ref()
            .or(body.output.as_ref())
            .filter(|output| !output.is_empty())
            .cloned()
            .unwrap_or_else(|| raw_output(&raw_output_value));
        let action = match self.kind.as_str() {
            "execute" => Some(CommandAction::Run),
            "read" => Some(CommandAction::Read),
            "search" => Some(CommandAction::Search),
            _ => None,
        };
        match action {
            Some(action) => {
                let command = match action {
                    CommandAction::Run => command_line(&input).map(|(line, _)| line),
                    _ => None,
                }
                .unwrap_or_else(|| self.title.clone());
                let label = match action {
                    // A read is labelled by what it read.
                    CommandAction::Read => body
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
                    working_directory: input["cwd"].as_str().unwrap_or_default().to_owned(),
                    action,
                    status,
                    exit_code: exit_code(&raw_output_value),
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
                input: if input.is_null() {
                    String::new()
                } else {
                    serde_json::to_string_pretty(&input).unwrap_or_default()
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
/// A patch past the bound is left out and says so, rather than shown in part
/// as if it were all of the change. Returns as well how many diffs were left
/// out altogether, and how many blocks hold something other than text.
fn contents(blocks: &[Value], emptied: Emptied) -> (String, Vec<FileChange>, usize, usize) {
    let mut output = String::new();
    let mut diffs = Vec::new();
    let mut left_out = 0;
    let mut unread = 0;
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
                } else {
                    unread += 1;
                }
            }
            Some("diff") if diffs.len() < MAX_DIFFS => {
                if let Some(mut change) = diff(block, emptied) {
                    match budget.checked_sub(change.diff.len()) {
                        Some(left) => budget = left,
                        None => {
                            change.diff = String::new();
                            change.patch_too_large = true;
                        }
                    }
                    diffs.push(change);
                } else {
                    left_out += 1;
                }
            }
            Some("diff") => left_out += 1,
            _ => unread += 1,
        }
    }
    (bounded(output), diffs, left_out, unread)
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

fn diff(block: &Value, emptied: Emptied) -> Option<FileChange> {
    let path = block["path"].as_str().filter(|path| !path.is_empty())?;
    let after = block["newText"].as_str()?;
    let before = block["oldText"].as_str();
    let kind = match before {
        None => ChangeKind::Added,
        Some(before) if after.is_empty() && deletes(Path::new(path), before, emptied) => {
            ChangeKind::Deleted
        }
        Some(_) => ChangeKind::Updated,
    };
    Some(FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.to_owned(),
        kind,
        diff: super::super::claude_edits::unified(before.unwrap_or_default(), after, ""),
        patch_too_large: false,
    })
}

/// What is known of a call whose diff has no new text, as ACP doesn't say what
/// becomes of the file.
#[derive(Clone, Copy)]
enum Emptied {
    /// The agent says that the call deletes.
    Deleted,
    /// The call may have yet to run, as one that is asked about has.
    Unknown,
    /// The call ran and went well.
    Done,
}

/// Whether a diff that leaves nothing of `before` deletes the file at `path`.
/// An agent may send only the lines it takes out of a file, or empty one that
/// stays. Someone may be asked to allow it, so it counts as a deletion unless
/// the file shows otherwise: it holds more than `before`, or is still there
/// after the call. Blank space beside `before` isn't more, as an agent can have
/// read the file without its last line break.
fn deletes(path: &Path, before: &str, emptied: Emptied) -> bool {
    let done = match emptied {
        Emptied::Deleted => return true,
        Emptied::Unknown => false,
        Emptied::Done => true,
    };
    if !path.is_absolute() {
        return true;
    }
    let Ok(file) = std::fs::metadata(path) else {
        return true;
    };
    if !file.is_file() {
        return true;
    }
    if done {
        return false;
    }
    if file.len() > MAX_COMPARED {
        return true;
    }
    let Ok(held) = std::fs::read(path) else {
        return true;
    };
    let held = String::from_utf8_lossy(&held);
    let blank = |text: &str| {
        text.chars()
            .all(|character| character.is_whitespace() || character == '\u{feff}')
    };
    match held.split_once(before) {
        Some((above, below)) if !before.is_empty() => blank(above) && blank(below),
        // Not the text it has, as where its line breaks were read as others.
        _ => true,
    }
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
    let mut named: Vec<String> = asked_command(input)
        .map(|(line, _)| line)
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

/// The command a call would run and the arguments that line states, as
/// Antigravity's `CommandLine` or as [`command_line`] reads another agent's.
fn asked_command(input: &Value) -> Option<(String, &'static [&'static str])> {
    const LINE: &[&str] = &["CommandLine"];
    input["CommandLine"]
        .as_str()
        .map(|line| (line.to_owned(), LINE))
        .filter(|(line, _)| !line.trim().is_empty())
        .or_else(|| command_line(input))
}

/// Whether Antigravity's own review says something of what `told` is about
/// that it leaves to a person, such as a hook of theirs that asks.
pub(super) fn reviewed(told: &Value) -> bool {
    !told["_meta"]["antigravity"]["autoReview"].is_null() && !guarded(told)
}

/// Whether what `told` is about was held only by the guard Antigravity keeps
/// on files such as `.env` and those in `.git` and `.vscode`. On some accounts
/// 1.6.4 applies it despite the bypass switch, while a command may do the same
/// to the same files unasked. A question that a hook forces comes with a
/// `trigger` that says so; the guard names none. Other things may be held in
/// the same words, so the files must be [guarded ones](is_guarded_file) too.
pub(super) fn guarded(told: &Value) -> bool {
    told["_meta"]["antigravity"]["autoReview"]
        == serde_json::json!({
            "decision": "escalated",
            "mode": crate::agent::antigravity::BYPASS_SESSION_MODE,
        })
}

/// Whether the file a diff is about holds what the diff says it replaces, or
/// nothing where it says that it adds the file. An agent calls a file new
/// without saying whether there is one at its path already.
fn replaces_nothing_unseen(diff: &Value) -> bool {
    let (Some(path), Some(after)) = (diff["path"].as_str(), diff["newText"].as_str()) else {
        return false;
    };
    let there = std::fs::symlink_metadata(path);
    match diff["oldText"].as_str() {
        None | Some("") => there.map_or_else(
            |error| error.kind() == std::io::ErrorKind::NotFound,
            |file| file.is_file() && file.len() == 0,
        ),
        Some(before) => {
            !after.is_empty()
                && std::fs::metadata(path)
                    .is_ok_and(|file| file.is_file() && file.len() <= MAX_COMPARED)
                && std::fs::read_to_string(path).is_ok_and(|text| text.contains(before))
        }
    }
}

/// Whether `input` holds a command, or something in a command's place that
/// can't be read as one.
fn may_run(input: &Value) -> bool {
    match input {
        Value::Null => false,
        Value::Object(input) => ["CommandLine", "command", "cmd"].iter().any(|name| {
            input
                .get(*name)
                .is_some_and(|command| !command.is_null() && command != "")
        }),
        _ => true,
    }
}

/// Whether every file that `input` names is one that `changed` knows. `named`
/// says that `input` is under a name for files.
fn names_only(input: &Value, named: bool, changed: &impl Fn(&str) -> bool) -> bool {
    match input {
        Value::String(text) => {
            let path = text.strip_prefix("file://").unwrap_or(text);
            // A file's new text may start so too, and has more lines.
            let looks_so = path.len() != text.len() || text.starts_with(['/', '~']);
            let named = named || (looks_so && !text.contains('\n'));
            !named || text.is_empty() || changed(path)
        }
        Value::Array(inputs) => inputs.iter().all(|input| names_only(input, named, changed)),
        Value::Object(inputs) => inputs.iter().all(|(name, input)| {
            let name = name.to_ascii_lowercase();
            let named = named || name.contains("file") || name.contains("path");
            names_only(input, named, changed)
        }),
        _ => true,
    }
}

/// Whether any diff among `blocks` does something to line breaks that no
/// patch shows.
fn unseen_line_breaks(blocks: &[Value]) -> bool {
    blocks.iter().any(|block| {
        block["type"] == "diff"
            && change_description::unseen_line_breaks(
                block["oldText"].as_str().unwrap_or_default(),
                block["newText"].as_str().unwrap_or_default(),
            )
    })
}

/// Whether `path` leads, through whatever links are on the way, to a file in
/// the real `folder` that isn't in a directory Git or an agent is set up in,
/// and that has no other name, which may be outside it.
fn is_own_file(path: &Path, folder: &Path) -> bool {
    const SETUP: &[&str] = &[".git", ".gemini", ".agents", ".agent", ".claude", ".codex"];
    let sole = |file: std::fs::Metadata| file.is_file() && file.nlink() == 1;
    if std::fs::symlink_metadata(path).is_ok() && !std::fs::metadata(path).is_ok_and(sole) {
        return false;
    }
    leads_into(path, folder).is_some_and(|within| {
        within.components().all(|part| {
            !SETUP
                .iter()
                .any(|setup| part.as_os_str().eq_ignore_ascii_case(setup))
        })
    })
}

/// Whether the absolute `path` leads, through whatever links are on the way,
/// to an environment file in the real `folder` or to what is in its `.git` or
/// `.vscode`, which are the files Antigravity's guard was seen to hold. One
/// with another name, which may be outside the folder, is not.
fn is_guarded_file(path: &Path, folder: &Path) -> bool {
    if std::fs::metadata(path).is_ok_and(|file| !file.is_dir() && file.nlink() != 1) {
        return false;
    }
    leads_into(path, folder).is_some_and(|within| {
        let named = |part: &std::ffi::OsStr, name: &str| part.eq_ignore_ascii_case(name);
        within.components().any(|part| {
            [".git", ".vscode"]
                .iter()
                .any(|name| named(part.as_os_str(), name))
        }) || within.file_name().is_some_and(|file| {
            named(file, ".env") || file.as_encoded_bytes().starts_with(b".env.")
        })
    })
}

/// Where in the real `folder` the absolute `path` leads, through whatever
/// links are on the way, or `None` where that is outside it or can't be told.
/// The file and the directories it would be the first in need not exist.
fn leads_into(path: &Path, folder: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let place = path
        .ancestors()
        .find_map(|place| match std::fs::symlink_metadata(place) {
            Ok(_) => Some(Some(place)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(None),
        })??;
    // A link that leads nowhere is followed by whoever writes to it.
    let real = std::fs::canonicalize(place).ok()?;
    let within = real.strip_prefix(folder).ok()?;
    let added = path.strip_prefix(place).ok()?;
    added
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then(|| within.join(added))
}

/// Whether an input holds a command and nothing else.
fn only_command(input: &Value) -> bool {
    input.as_object().is_some_and(|input| {
        input.len() == 1
            && input
                .keys()
                .all(|key| matches!(key.as_str(), "command" | "cmd" | "CommandLine"))
    })
}

/// The command in `command` or `cmd`, a line or a list of words, with the
/// words of `args` after it, and which arguments the line states; or the
/// input itself when it is a line or a list of words. A word a shell would
/// read as more than itself is quoted. `None` when any holds something other
/// than words: a command shown without part of it would look like another
/// one.
fn command_line(input: &Value) -> Option<(String, &'static [&'static str])> {
    const COMMAND: &[&str] = &["command", "args"];
    const CMD: &[&str] = &["cmd", "args"];
    const NONE: &[&str] = &[];
    fn words(argv: &[Value]) -> Option<String> {
        argv.iter()
            .map(|word| word.as_str().map(crate::process::shell_quote))
            .collect::<Option<Vec<_>>>()
            .map(|words| words.join(" "))
    }
    let (command, keys) = match input {
        Value::Object(input) if input.contains_key("command") => (&input["command"], COMMAND),
        Value::Object(input) => (input.get("cmd")?, CMD),
        input => (input, NONE),
    };
    let mut line = match command {
        Value::String(command) => command.clone(),
        Value::Array(argv) => words(argv)?,
        _ => return None,
    };
    let arguments = match &input["args"] {
        Value::Null => String::new(),
        Value::String(arguments) => arguments.clone(),
        Value::Array(argv) => words(argv)?,
        _ => return None,
    };
    if line.trim().is_empty() {
        return None;
    }
    if !arguments.is_empty() {
        line.push(' ');
        line.push_str(&arguments);
    }
    Some((line, keys))
}

/// A call's arguments as lines to read, or nothing when it has none.
fn readable(input: &Value) -> String {
    if input.is_null() || crate::chat::readable::is_empty(&input.to_string()) {
        String::new()
    } else {
        crate::chat::readable::value(input)
    }
}

/// The files a call names that nothing else in its request does, a line each.
fn other_places(locations: &[String], named: impl Fn(&str) -> bool) -> String {
    let others: Vec<_> = locations
        .iter()
        .map(String::as_str)
        .filter(|place| !named(place))
        .collect();
    others.join("\n")
}

/// The most text an argument beside a patch is repeated in.
const MAX_BESIDE_PATCH: usize = 1024;

/// The arguments agents repeat a patched file's path and text in. Any other
/// that reads like the patch can still be something to act on, as a command
/// to run after the edit is.
fn repeats_patch(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect();
    [
        "path",
        "file",
        "filename",
        "filepath",
        "absolutepath",
        "targetfile",
        "old",
        "new",
        "oldtext",
        "newtext",
        "oldstring",
        "newstring",
        "oldstr",
        "newstr",
        "oldcontent",
        "newcontent",
        "content",
        "contents",
        "codecontent",
        "targetcontent",
        "replacementcontent",
        "replacementchunks",
        "text",
        "edits",
        "diff",
        "patch",
    ]
    .contains(&key.as_str())
}

/// Whether whoever is asked sees all of `diffs`: each has lines to draw, and
/// none is left out for the room it takes.
fn draws_all(diffs: &[chat::FileChange]) -> bool {
    diffs.iter().all(|change| change.undrawn().is_none())
        && diffs.iter().map(|change| change.diff.len()).sum::<usize>()
            <= chat::subject::MAX_CARRIED_PATCH
}

/// Takes from `input` the edit that Antigravity states as arguments beside
/// the `content` that shows it, where the two are known to be one: made to the
/// text a diff has as the file's old one, the edit gives the new one to the
/// byte. Whatever says more than its diff, or less, stays to be read. Only for
/// diffs that are drawn whole.
fn drop_restated_edit(input: &mut Value, content: &Value) {
    let Some(arguments) = input.as_object_mut() else {
        return;
    };
    let restated = restated_edit(arguments, content).unwrap_or(&[]);
    arguments.retain(|key, _| !restated.contains(&key.as_str()));
}

/// The arguments that say what the diffs in `content` do and nothing else.
fn restated_edit(
    arguments: &serde_json::Map<String, Value>,
    content: &Value,
) -> Option<&'static [&'static str]> {
    const ONE: &[&str] = &["Target", "Replacement"];
    const SEVERAL: &[&str] = &["Edits"];
    let path = arguments.get("Path")?.as_str()?;
    let diffs = content
        .as_array()?
        .iter()
        .filter(|block| block["type"] == "diff")
        .map(|block| {
            // All of the arguments are about the one file.
            (block["path"].as_str()? == path)
                .then_some((block["oldText"].as_str()?, block["newText"].as_str()?))
        })
        .collect::<Option<Vec<_>>>()?;
    let pair = |edit: &'_ serde_json::Map<String, Value>| {
        Some([
            edit.get("Target")?.as_str()?.to_owned(),
            edit.get("Replacement")?.as_str()?.to_owned(),
        ])
    };
    let (edits, names) = match arguments.get("Edits") {
        Some(edits) => {
            // Which of two ways to state it counts is not known.
            if ONE.iter().any(|name| arguments.contains_key(*name)) {
                return None;
            }
            let edits = edits.as_array()?.iter().map(|edit| {
                edit.as_object()
                    .filter(|edit| edit.len() == ONE.len())
                    .and_then(pair)
            });
            (edits.collect::<Option<Vec<_>>>()?, SEVERAL)
        }
        None => (vec![pair(arguments)?], ONE),
    };
    if edits.is_empty() || edits.len() > MAX_DIFFS {
        return None;
    }
    let shown = match diffs.as_slice() {
        [(before, after)] => gives(before, &edits, after),
        // One diff for each edit.
        diffs => {
            diffs.len() == edits.len()
                && diffs
                    .iter()
                    .zip(edits.chunks(1))
                    .all(|((before, after), edit)| gives(before, edit, after))
        }
    };
    shown.then_some(names)
}

/// Whether `edits`, one after another, turn `before` into `after`. Each has to
/// find its text in one place alone: in which of two it would be put isn't
/// said.
fn gives(before: &str, edits: &[[String; 2]], after: &str) -> bool {
    let mut text = before.to_owned();
    for [target, replacement] in edits {
        let place = (!target.is_empty())
            .then(|| text.find(target.as_str()))
            .flatten();
        let Some(place) = place.filter(|place| text.rfind(target.as_str()) == Some(*place)) else {
            return false;
        };
        text.replace_range(place..place + target.len(), replacement);
    }
    text == after
}

/// What a call that comes with patches is asked with beyond them, as lines
/// to read, and whether some of it is too long to be among them. Agents
/// repeat the file and its old and new text as arguments, which the patches
/// already show; anything else is stated.
fn beside_patches(input: Value, changes: &[FileChange]) -> (String, bool) {
    let lines: HashSet<&str> = changes
        .iter()
        .flat_map(|change| change.diff.lines())
        .filter_map(|line| line.strip_prefix(['+', '-', ' ']))
        .collect();
    let is_path = |text: &str| {
        changes
            .iter()
            .any(|change| std::path::Path::new(&change.path).ends_with(text))
    };
    // A single word can be a setting that happens to read like a line.
    let in_patch = |text: &str| {
        text.trim().contains(char::is_whitespace) && text.lines().all(|line| lines.contains(line))
    };
    fn shown(key: &str, value: &Value, text: &dyn Fn(&str) -> bool) -> bool {
        match value {
            Value::Null => true,
            Value::String(value) => value.is_empty() || repeats_patch(key) && text(value),
            Value::Array(values) => values.iter().all(|value| shown(key, value, text)),
            Value::Object(values) => values.iter().all(|(key, value)| shown(key, value, text)),
            Value::Bool(_) | Value::Number(_) => false,
        }
    }
    let Value::Object(arguments) = input else {
        return (readable(&input), false);
    };
    let mut too_long = false;
    let others = arguments
        .into_iter()
        .filter(|(key, value)| !shown(key, value, &|text: &str| is_path(text) || in_patch(text)))
        .map(|(key, value)| {
            let text = readable(&value);
            let value = if text.len() > MAX_BESIDE_PATCH {
                too_long = true;
                Value::String(format!(
                    "{} lines, too long to repeat here",
                    text.lines().count()
                ))
            } else {
                value
            };
            (key, value)
        })
        .collect();
    (readable(&Value::Object(others)), too_long)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::protocol::spill::RESIDENT_BYTES;
    use serde_json::json;

    #[test]
    fn only_a_file_that_goes_is_said_to_be_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.rs");
        let path = file.to_str().unwrap();
        let kind = |path: &str, before: &str, emptied| {
            let block = json!({"type": "diff", "path": path, "oldText": before, "newText": ""});
            diff(&block, emptied).unwrap().kind
        };
        let all = "one\ntwo\nthree\n";
        std::fs::write(&file, all).unwrap();
        // Lines taken out of a file that stays, unless the agent says it goes.
        for (emptied, is) in [
            (Emptied::Unknown, ChangeKind::Updated),
            (Emptied::Done, ChangeKind::Updated),
            (Emptied::Deleted, ChangeKind::Deleted),
        ] {
            assert_eq!(kind(path, "two\n", emptied), is);
        }
        // All of it, also as an agent reads it that leaves out a byte order
        // mark and the last line break, or has other line breaks.
        for held in [all, "\u{feff}one\ntwo\nthree\n", "one\r\ntwo\r\nthree\r\n"] {
            std::fs::write(&file, held).unwrap();
            for before in [all, "one\ntwo\nthree"] {
                assert_eq!(kind(path, before, Emptied::Unknown), ChangeKind::Deleted);
            }
        }
        // Text the file doesn't have: what it does to the file isn't known.
        assert_eq!(kind(path, "four\n", Emptied::Unknown), ChangeKind::Deleted);
        // Nothing in it, before the call and after.
        std::fs::write(&file, "").unwrap();
        for before in ["", all] {
            assert_eq!(kind(path, before, Emptied::Unknown), ChangeKind::Deleted);
            assert_eq!(kind(path, before, Emptied::Done), ChangeKind::Updated);
        }
        // Duplicate lines: removing one leaves the same text on disk after completion.
        std::fs::write(&file, "item\n").unwrap();
        assert_eq!(kind(path, "item\n", Emptied::Done), ChangeKind::Updated);
        // Gone.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(kind(path, all, Emptied::Done), ChangeKind::Deleted);
        // Where a path given in part leads isn't known.
        assert_eq!(
            kind("config.rs", "two\n", Emptied::Done),
            ChangeKind::Deleted
        );
    }

    #[test]
    fn completed_edit_removing_duplicate_lines_from_existing_file_stays_updated() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("items.txt");
        // After removing one "item\n" from "item\nitem\n", the remaining file holds "item\n".
        std::fs::write(&file, "item\n").unwrap();
        let mut calls = Calls::default();
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call",
            "kind": "edit",
            "status": "completed",
            "content": [{"type": "diff", "path": file, "oldText": "item\n", "newText": ""}],
        });
        let (_, item) = calls.merge(true, &update, None).unwrap();
        match item {
            ItemContent::Changes { changes, status } => {
                assert_eq!(status, ToolStatus::Succeeded);
                assert_eq!(changes.len(), 1);
                assert_eq!(changes[0].kind, ChangeKind::Updated);
            }
            other => panic!("expected Changes, got {other:?}"),
        }
    }

    /// The card that asks says that a file goes wherever it may.
    #[test]
    fn a_request_to_take_lines_out_doesnt_ask_to_delete_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config.rs");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        for (kind, before, asks) in [
            ("edit", "two\n", "Agent wants to edit a file"),
            ("edit", "one\ntwo\n", "Agent wants to delete a file"),
            ("delete", "two\n", "Agent wants to delete a file"),
        ] {
            let mut calls = Calls::default();
            let asked = json!({"toolCallId": "call", "kind": kind, "status": "completed",
                "content": [{"type": "diff", "path": file, "oldText": before, "newText": ""}]});
            calls.merge(false, &asked, None).unwrap();
            assert_eq!(calls.subject("call", "Agent", &asked).heading, asks);
        }
    }

    #[test]
    fn large_tool_calls_spill_within_resident_budget_and_preserve_sparse_updates() {
        let mut calls = Calls::default();
        let big = "x".repeat(512 * 1024);

        for index in 0..8 {
            let id = format!("call-{index}");
            let update = json!({
                "toolCallId": id,
                "title": format!("Run command {index}"),
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "command": format!("echo {index}"), "cwd": "/tmp" },
                "content": [{ "type": "content", "content": { "type": "text", "text": big } }],
            });
            let _ = calls.merge(true, &update, None).unwrap();
        }

        assert!(
            calls.bodies.resident_bytes <= RESIDENT_BYTES,
            "resident bytes {} exceeded budget {RESIDENT_BYTES}",
            calls.bodies.resident_bytes
        );
        assert!(
            calls.calls.values().any(|call| call.body.is_spilled()),
            "overflowing tool bodies should spill to disk"
        );

        // A sparse completion update on a spilled call retains its command, cwd,
        // and previously recorded output losslessly.
        let spilled_id = calls
            .calls
            .iter()
            .find(|(_, call)| call.body.is_spilled())
            .map(|(id, _)| id.clone())
            .unwrap();
        let (_, item) = calls
            .merge(
                true,
                &json!({
                    "toolCallId": spilled_id,
                    "status": "completed",
                    "rawOutput": { "exitCode": 0 },
                }),
                None,
            )
            .unwrap();
        match item {
            ItemContent::Command {
                command,
                working_directory,
                output,
                status,
                exit_code,
                ..
            } => {
                assert!(command.starts_with("echo "));
                assert_eq!(working_directory, "/tmp");
                assert_eq!(output.len(), big.len());
                assert_eq!(status, ToolStatus::Succeeded);
                assert_eq!(exit_code, Some(0));
            }
            other => panic!("expected Command, got {other:?}"),
        }
    }
}
