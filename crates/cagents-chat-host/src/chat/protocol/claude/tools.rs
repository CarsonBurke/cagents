use super::*;

/// A call of one of Claude Code's to-do tools, which together keep the
/// conversation's plan: `TodoWrite` replaces the whole list, its successors
/// `TaskCreate` and `TaskUpdate` add one task or change one, and `TaskList`
/// resyncs the list from Claude Code's current task snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PlanCall {
    Replace(Vec<chat::PlanStep>),
    Create {
        subject: String,
    },
    Update {
        id: String,
        subject: Option<String>,
        /// `None` leaves the status; `Some(None)` deletes the task.
        status: Option<Option<chat::PlanState>>,
    },
    List,
}

pub(super) fn is_plan_tool(name: &str) -> bool {
    matches!(name, "TodoWrite" | "TaskCreate" | "TaskUpdate" | "TaskList")
}

/// A to-do item's state as Claude Code names it.
pub(super) fn todo_state(status: &str) -> chat::PlanState {
    match status {
        "completed" => chat::PlanState::Done,
        "in_progress" => chat::PlanState::Active,
        _ => chat::PlanState::Pending,
    }
}

/// A task's ID, which Claude Code writes as a string and older calls may
/// write as a number.
pub(super) fn task_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.trim().is_empty() => Some(id.trim().to_owned()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

impl PlanCall {
    /// What a call of `name` with `input` does to the plan. `None` for any
    /// other tool, or a call whose input has not arrived.
    pub(super) fn of(name: &str, input: &Value) -> Option<Self> {
        let text = |value: &Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        match name {
            "TodoWrite" => Some(Self::Replace(
                input["todos"]
                    .as_array()?
                    .iter()
                    .filter_map(|todo| {
                        Some(chat::PlanStep {
                            text: text(&todo["content"])?,
                            status: todo_state(todo["status"].as_str().unwrap_or_default()),
                        })
                    })
                    .collect(),
            )),
            "TaskCreate" => Some(Self::Create {
                subject: text(&input["subject"])?,
            }),
            "TaskUpdate" => Some(Self::Update {
                id: task_id(&input["taskId"])?,
                subject: text(&input["subject"]),
                status: input["status"]
                    .as_str()
                    .map(|status| (status != "deleted").then(|| todo_state(status))),
            }),
            "TaskList" => Some(Self::List),
            _ => None,
        }
    }
}

/// The tasks Claude Code's `TaskCreate` and `TaskUpdate` keep, in the order
/// they were created, as the conversation's plan.
#[derive(Debug, Default)]
pub(super) struct PlanTasks {
    pub(super) tasks: Vec<(String, chat::PlanStep)>,
}

impl PlanTasks {
    /// Apply a call that succeeded with the structured result `result` and
    /// the text `said`, returning the plan it leaves when it changed one.
    pub(super) fn apply(
        &mut self,
        call: PlanCall,
        result: &Value,
        said: &str,
    ) -> Option<Vec<chat::PlanStep>> {
        match call {
            PlanCall::Replace(steps) => {
                self.tasks.clear();
                return Some(steps);
            }
            PlanCall::Create { subject } => {
                // Claude Code numbers the task in its result:
                // {"task":{"id":"1",…}}, or "Task #1 created successfully".
                let id = task_id(&result["task"]["id"]).or_else(|| {
                    let rest = said.trim().strip_prefix("Task #")?;
                    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
                    (!digits.is_empty()).then(|| digits.to_owned())
                })?;
                let step = chat::PlanStep {
                    text: subject,
                    status: chat::PlanState::Pending,
                };
                match self.tasks.iter_mut().find(|(known, _)| *known == id) {
                    Some((_, known)) => *known = step,
                    None => {
                        if self.tasks.len() >= MAX_PLAN_TASKS {
                            self.tasks.remove(0);
                        }
                        self.tasks.push((id, step));
                    }
                }
            }
            PlanCall::Update {
                id,
                subject,
                status,
            } => {
                let at = self.tasks.iter().position(|(known, _)| *known == id)?;
                match status {
                    Some(None) => {
                        self.tasks.remove(at);
                    }
                    status => {
                        let step = &mut self.tasks[at].1;
                        if let Some(subject) = subject {
                            step.text = subject;
                        }
                        if let Some(Some(status)) = status {
                            step.status = status;
                        }
                    }
                }
            }
            PlanCall::List => {
                let parsed = parse_task_list(result, said)?;
                self.tasks.clear();
                for (id, step) in parsed {
                    match self.tasks.iter_mut().find(|(known, _)| *known == id) {
                        Some((_, known)) => *known = step,
                        None => {
                            if self.tasks.len() >= MAX_PLAN_TASKS {
                                self.tasks.remove(0);
                            }
                            self.tasks.push((id, step));
                        }
                    }
                }
            }
        }
        Some(self.tasks.iter().map(|(_, step)| step.clone()).collect())
    }
}

/// Parses a `TaskList` tool result from its structured `tasks` array or text
/// listing (`#<id> [<status>] <subject>`), returning `None` if neither form is
/// recognized so an unfamiliar output never wipes an existing plan.
fn parse_task_list(result: &Value, said: &str) -> Option<Vec<(String, chat::PlanStep)>> {
    if let Some(entries) = result["tasks"].as_array() {
        if entries.is_empty() {
            return Some(Vec::new());
        }
        let mut parsed = Vec::new();
        let mut recognized = false;
        for entry in entries {
            let Some(id) = task_id(&entry["id"]) else {
                continue;
            };
            let status = entry["status"].as_str().unwrap_or_default();
            if status == "deleted" {
                recognized = true;
                continue;
            }
            let Some(subject) = entry["subject"]
                .as_str()
                .map(str::trim)
                .filter(|subject| !subject.is_empty())
            else {
                continue;
            };
            recognized = true;
            parsed.push((
                id,
                chat::PlanStep {
                    text: subject.to_owned(),
                    status: todo_state(status),
                },
            ));
        }
        if recognized {
            return Some(parsed);
        }
    }
    let cleaned = harness_framing(said.to_owned());
    let trimmed = cleaned.trim();
    let empty_text = trimmed.trim_end_matches('.');
    if empty_text.eq_ignore_ascii_case("No tasks found")
        || empty_text.eq_ignore_ascii_case("No tasks")
    {
        return Some(Vec::new());
    }
    let mut parsed = Vec::new();
    let mut recognized = false;
    for line in trimmed.lines() {
        match parse_task_list_line(line) {
            Some(Some(task)) => {
                recognized = true;
                parsed.push(task);
            }
            Some(None) => recognized = true,
            None => {}
        }
    }
    recognized.then_some(parsed)
}

/// Returns `Some(Some(task))` for a live task line, `Some(None)` for a
/// `[deleted]` line, and `None` for an unrecognized line.
fn parse_task_list_line(line: &str) -> Option<Option<(String, chat::PlanStep)>> {
    let rest = line.trim().strip_prefix('#')?;
    let (id, rest) = rest.split_once(char::is_whitespace)?;
    if id.is_empty() {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('[')?;
    let (status, rest) = rest.split_once(']')?;
    let status = match status.trim() {
        "completed" => Some(chat::PlanState::Done),
        "in_progress" => Some(chat::PlanState::Active),
        "pending" => Some(chat::PlanState::Pending),
        "deleted" => None,
        _ => return None,
    };
    let mut subject = rest.trim();
    loop {
        let Some(without_paren) = subject.strip_suffix(')') else {
            break;
        };
        let Some((head, tail)) = without_paren.rsplit_once(" (") else {
            break;
        };
        if tail.contains(')') || !(tail.starts_with("blocked by #") || tail.starts_with("owner: "))
        {
            break;
        }
        let head = head.trim_end();
        if head.is_empty() {
            break;
        }
        subject = head;
    }
    if subject.is_empty() {
        return None;
    }
    Some(status.map(|status| {
        (
            id.to_owned(),
            chat::PlanStep {
                text: subject.to_owned(),
                status,
            },
        )
    }))
}

/// The most tasks a conversation's plan keeps; past it the oldest go.
pub(super) const MAX_PLAN_TASKS: usize = 256;

/// Map a Claude tool call onto the transcript's richer variants.
///
/// Only Claude's own built-in tools are classified, because the tool's name is
/// what makes the intent unambiguous; an arbitrary tool's arguments are not
/// evidence of what it does. MCP tools and subagent tasks stay a tool
/// disclosure, and so does a built-in whose defining input has not arrived
/// yet, since a command item without its command tells the view less than the
/// tool call it came from.
pub(super) fn tool_content(name: &str, input: &Value, cwd: &Path) -> ItemContent {
    // Older Claude Code versions called the Agent tool Task.
    let name = if name == "Task" { "Agent" } else { name };
    if let Some(changes) = super::super::claude_edits::changes(name, input) {
        return ItemContent::Changes {
            changes,
            status: ToolStatus::Running,
        };
    }
    let session = || cwd.to_string_lossy().into_owned();
    // Claude's search tools walk `path` and fall back to the session directory
    // when it is absent, which is what the provider itself does.
    let scope = || match input["path"].as_str().filter(|path| !path.is_empty()) {
        Some(path) => path.to_owned(),
        None => session(),
    };
    let pattern = string(input, "pattern");
    let file = string(input, "file_path");
    match name {
        "Bash" if !string(input, "command").is_empty() => command_content(
            // Claude writes its own short summary of the command it is running.
            string(input, "description").into(),
            string(input, "command").into(),
            session(),
            CommandAction::Run,
        ),
        // What a read, a search or a listing acted on is its label; the view
        // supplies the verb, from the action.
        "Read" if !file.is_empty() => {
            command_content(file.into(), file.into(), session(), CommandAction::Read)
        }
        "Grep" if !pattern.is_empty() => command_content(
            pattern.into(),
            pattern.into(),
            scope(),
            CommandAction::Search,
        ),
        "Glob" if !pattern.is_empty() => {
            command_content(pattern.into(), pattern.into(), scope(), CommandAction::List)
        }
        _ => ItemContent::Tool {
            name: name.into(),
            input: input.to_string(),
            output: String::new(),
            status: ToolStatus::Running,
        },
    }
}
pub(super) fn command_content(
    label: String,
    command: String,
    working_directory: String,
    action: CommandAction,
) -> ItemContent {
    ItemContent::Command {
        label,
        command,
        working_directory,
        action,
        status: ToolStatus::Running,
        // Claude reports no duration for its tools, and an exit status only
        // for a command that failed or ran in the background; an inferred one
        // would be indistinguishable in the view from a measured one.
        exit_code: None,
        duration_ms: None,
        output: String::new(),
    }
}
/// A history page's items, each once: where it first appeared, as it last
/// stood. Replaying a tool reports its call and then its result as the same
/// item, and a page keeps an item's first copy.
pub(super) fn settled(events: Vec<Event>) -> Vec<Item> {
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut page: Vec<Item> = Vec::new();
    for event in events {
        match event {
            Event::Item(item) => {
                if let Some(&position) = positions.get(&item.id) {
                    page[position] = item;
                } else {
                    positions.insert(item.id.clone(), page.len());
                    page.push(item);
                }
            }
            Event::ToolSettlement {
                parent: None,
                id,
                status,
                exit_code,
                detail,
            } => {
                if let Some(&position) = positions.get(&id) {
                    let item = &mut page[position];
                    item.settle_tool(status, exit_code, detail, item.at);
                }
            }
            _ => {}
        }
    }
    page
}
pub(super) fn command_exit_code(text: &str) -> Option<i32> {
    text.strip_prefix("Exit code ")
        .and_then(|rest| rest.split(['\n', ' ']).next())
        .and_then(|code| code.parse().ok())
}

/// `blocked` is whether Claude Code's permission check reported blocking the
/// call, so that its failing is the block.
pub(super) fn tool_result_status(
    failed: bool,
    blocked: bool,
    text: &str,
    structured: &Value,
) -> ToolStatus {
    if failed {
        refusal(text, structured)
            .or(blocked.then_some(ToolStatus::Denied))
            .unwrap_or(ToolStatus::Failed)
    } else {
        ToolStatus::Succeeded
    }
}

/// Attach a tool result to whichever variant the call was mapped to, so that a
/// richer mapping never costs the result the provider reported.
///
/// `edit` is the tool an edit was made with, `input` the call's own input
/// where it is still held, and `structured` what Claude Code reported beside
/// the result's text.
pub(super) fn apply_result(
    content: &mut ItemContent,
    text: String,
    failed: bool,
    blocked: bool,
    edit: Option<&str>,
    input: Option<&str>,
    structured: &Value,
) {
    let result = tool_result_status(failed, blocked, &text, structured);
    let text = harness_framing(text);
    let text = if failed { harness_error(text) } else { text };
    match content {
        ItemContent::Changes { changes, status } if !failed => {
            super::super::claude_edits::applied(changes, structured);
            *status = result;
        }
        // An edit that failed changed nothing, and why it failed is the one
        // thing a reader needs: a patch has nowhere to say it, so the step
        // goes back to being the tool call it was, carrying the message.
        ItemContent::Changes { changes, .. } => {
            let input = input.map(str::to_owned).unwrap_or_else(|| {
                json!({"file_path": changes.first().map(|change| change.path.as_str())}).to_string()
            });
            *content = ItemContent::Tool {
                name: edit.unwrap_or("Edit").into(),
                input,
                output: text,
                status: result,
            };
        }
        // Only a shell command's result is what a terminal was written to: a
        // file that was read is shown as the bytes it holds.
        ItemContent::Command {
            output,
            status,
            exit_code,
            action: CommandAction::Run,
            ..
        } => {
            // Claude Code puts a failed command's exit status at the head of
            // its output, which is the only place it reports one.
            if failed {
                *exit_code = command_exit_code(&text);
            }
            *output = super::super::terminal_output::display(match result {
                // The tags around an abort are Claude Code's framing for the
                // model; the reader is shown the sentence.
                ToolStatus::Stopped => text
                    .trim()
                    .strip_prefix("<error>")
                    .and_then(|inner| inner.strip_suffix("</error>"))
                    .map(str::to_owned)
                    .unwrap_or(text),
                _ => text,
            });
            *status = result;
        }
        ItemContent::Tool {
            name,
            output,
            status,
            ..
        } if name == "WebSearch" => {
            *output = search_links(text);
            *status = result;
        }
        ItemContent::Command { output, status, .. } | ItemContent::Tool { output, status, .. } => {
            *output = text;
            *status = result;
        }
        // `tool_content` maps a Claude tool call to `Command`, `Changes` or
        // `Tool` and to nothing else, so the remaining variants never hold a
        // Claude tool result.
        ItemContent::Text { .. }
        | ItemContent::WebSearch { .. }
        | ItemContent::Image { .. }
        | ItemContent::Delivery { .. } => {}
    }
}

/// A web search's result with its `Links: [...]` line, a JSON array of the
/// pages found, as one page to a line pair: its title, then its address.
pub(super) fn search_links(text: String) -> String {
    let mut readable = String::with_capacity(text.len());
    let mut changed = false;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            readable.push('\n');
        }
        let links = line
            .strip_prefix("Links: ")
            .and_then(|links| serde_json::from_str::<Vec<Value>>(links).ok());
        let Some(links) = links else {
            readable.push_str(line);
            continue;
        };
        changed = true;
        readable.push_str("Links:");
        // A blank line between pages, as between a search's results.
        for (index, link) in links.iter().enumerate() {
            if index > 0 {
                readable.push('\n');
            }
            for part in [string(link, "title"), string(link, "url")] {
                let part = part.trim();
                if !part.is_empty() {
                    readable.push('\n');
                    readable.push_str(part);
                }
            }
        }
    }
    if changed { readable } else { text }
}

/// A result without the elements Claude Code adds around it for the model:
/// a long output it saved to a file arrives as `<persisted-output>` holding
/// where and a preview, an agent's report is led by the tools it used and
/// followed by its token `<usage>`, and a reminder can trail any result. The
/// reader is shown the result. Only whole elements at either end are
/// framing; the same tags inside are what the tool returned.
pub(super) fn harness_framing(text: String) -> String {
    // Whitespace is the tool's own unless framing is taken from beside it:
    // a listing's first line may be indented.
    // A line of its own is left whole, so only line breaks go with a tag.
    const BREAKS: &[char] = &['\n', '\r'];
    let mut body = without_reminders(&text);
    let mut framed = body.len() != text.len();
    if let Some(inner) = persisted_output(body) {
        (body, framed) = (inner.trim_start_matches(BREAKS), true);
    }
    if let Some((_, rest)) = framing_element(body.trim_start(), "tools-used-before-summary") {
        (body, framed) = (rest.trim_start_matches(BREAKS), true);
    }
    if framed {
        body.trim_end().to_owned()
    } else {
        text
    }
}

/// The body of the `name` element `text` starts with, and what follows it.
fn framing_element<'a>(text: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let rest = text
        .strip_prefix('<')?
        .strip_prefix(name)?
        .strip_prefix('>')?;
    rest.split_once(&format!("</{name}>"))
}

/// A result without the token usage and reminders that end it. They follow
/// everything else, persisted output included.
pub(super) fn without_reminders(text: &str) -> &str {
    let mut body = text;
    loop {
        let trimmed = body.trim_end();
        let Some(open) = ["usage", "system-reminder"].into_iter().find_map(|name| {
            let open = trimmed
                .strip_suffix(&format!("</{name}>"))?
                .rfind(&format!("<{name}>"))?;
            framing_element(&trimmed[open..], name)
                .is_some_and(|(_, after)| after.is_empty())
                .then_some(open)
        }) else {
            return body;
        };
        body = &trimmed[..open];
    }
}

/// What the `<persisted-output>` element holds that is all of `result`.
pub(super) fn persisted_output(result: &str) -> Option<&str> {
    match framing_element(result.trim(), "persisted-output")? {
        (inner, "") => Some(inner),
        _ => None,
    }
}

/// A failed call's result without the `<tool_use_error>` tags Claude Code
/// wraps around an error its harness raised, rather than the tool, such as
/// a refused input or a blocked command. The tags and the `Error: ` they
/// often hold are framing for the model; the reader is shown the sentence.
/// A call to a tool Claude Code doesn't have says so plainly. An MCP tool
/// is missing the same way when its server failed to start or dropped, so
/// that case points at the server rather than at the model.
pub(super) fn harness_error(text: String) -> String {
    let Some(inner) = text
        .trim()
        .strip_prefix("<tool_use_error>")
        .and_then(|rest| rest.strip_suffix("</tool_use_error>"))
    else {
        return text;
    };
    let inner = inner.trim();
    let inner = inner.strip_prefix("Error: ").unwrap_or(inner);
    let Some(rest) = inner.strip_prefix("No such tool available: ") else {
        return inner.to_owned();
    };
    // A suggestion may follow the name, as in `Tasks. Did you mean Task?`;
    // a tool's name holds no `. `.
    let (tool, hint) = rest.trim().split_once(". ").unwrap_or((rest.trim(), ""));
    let said = match Some(tool)
        .filter(|tool| !tool.is_empty() && !tool.contains(char::is_whitespace))
    {
        Some(tool) if tool.starts_with("mcp__") => {
            format!(
                "Claude called {tool}, which isn't available. Its MCP server may not be connected."
            )
        }
        Some(tool) => super::super::unknown_tool("Claude", tool),
        None => return inner.to_owned(),
    };
    if hint.is_empty() {
        said
    } else {
        format!("{said}\n{hint}")
    }
}

/// How long a stop Claude Code recorded waits for its answer to the
/// person's Stop before it shows all the same.
pub(super) const HELD_STOP_NOTICE_WAIT: Duration = Duration::from_millis(1500);

/// A stop's marker held for Claude Code's answer to the person's Stop.
#[derive(Debug)]
pub(super) struct HeldStopNotice {
    pub(super) marker: Item,
    pub(super) generation: u64,
    pub(super) peer: String,
    pub(super) since: Instant,
    /// Shown already, as the turn went idle or the wait ran out: a message
    /// the answer says the stopped turn took in then moves it below that.
    pub(super) shown: bool,
}

pub(super) enum IdleResult {
    /// An untagged idle that needs a Stop acknowledgement for this turn.
    AwaitingStop,
    WaitingForResult(Instant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StopProgress {
    Pending,
    Accepted { reader: bool },
}

/// Who asked for a Stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StopBy {
    /// The person, in the conversation: the turn's outcome says so.
    Reader,
    /// Someone from outside it, as `cagents agent interrupt` does, who may
    /// have asked for the background `subagents` to end with the turn.
    Owner { subagents: bool },
    /// The daemon, for its own ends, such as an update or a follow-up that
    /// takes the turn's place.
    Daemon,
}

impl StopBy {
    /// Whether what was queued before the Stop waits for the reader.
    pub(super) fn holds_queue(self) -> bool {
        self != Self::Daemon
    }
}

pub(super) struct StopRequest {
    pub(super) request_id: String,
    pub(super) generation: u64,
    pub(super) reader: bool,
    pub(super) in_courier_gap: bool,
    pub(super) held_message: Option<String>,
}

/// A request that reads or changes the permission settings.
pub(super) fn permission_control(request: &Value) -> bool {
    string(request, "subtype") == "get_settings"
        || request["_cagents_permissions"].as_bool() == Some(true)
}

/// A request that carries a change to the permission settings Claude has yet
/// to confirm: one to make once a read is answered, one sent, or the read
/// that confirms it.
pub(super) fn changes_permissions(request: &Value) -> bool {
    request.get("_cagents_permission_update").is_some()
        || request.get("_cagents_deferred_update").is_some()
}

/// The change `request` was sent to make or to confirm. One that still waits
/// for a read isn't among them: Claude has not seen it.
pub(super) fn sent_permission_change(request: &Value) -> Option<chat::PermissionSettingsUpdate> {
    let update = request.get("_cagents_permission_update")?;
    serde_json::from_value(update.clone()).ok()
}

/// What a failed answer to a [`permission_control`] request means.
pub(super) fn permission_failure(request: &Value) -> &'static str {
    if !changes_permissions(request) {
        "Claude couldn't report its permission settings"
    } else if string(request, "subtype") == "get_settings"
        && request.get("_cagents_permission_update").is_some()
    {
        // Claude had taken the change, and only the read after it failed.
        "Claude took the permission settings change but couldn't confirm it"
    } else {
        "Claude couldn't change its permission settings"
    }
}

pub(super) fn interrupt_generation(request: &Value) -> Option<u64> {
    if request["subtype"] == "interrupt" {
        request["_cagents_turn"].as_u64()
    } else {
        None
    }
}

pub(super) fn publish_turn_outcome(
    key: Option<String>,
    outcome: crate::notifications::Kind,
    execution: Option<crate::model::RunId>,
    step: &mut Step,
) {
    TurnBoundary::Finished { key, outcome }.publish(&mut step.events);
    if let Some(run) = execution {
        RunActivity::Finished { outcome }.publish(run, &mut step.events);
    }
}

/// Whether a result says its turn failed. Claude Code can name an error, such
/// as `error_max_turns`, without marking the result as one.
pub(super) fn reports_failure(frame: &Value) -> bool {
    frame["is_error"] == true || string(frame, "subtype").starts_with("error_")
}

/// Whether a main-turn result says only that the turn was cut short: stopped
/// while streaming or running tools, as Claude Code ends a turn it interrupts.
/// Claude Code 2.1.296 words it as `error_during_execution` with nothing but
/// its own diagnostics, or as a success that stopped for tool use, and names
/// an abort as the terminal reason where it gives one.
pub(super) fn cut_short(frame: &Value) -> bool {
    if frame
        .get("terminal_reason")
        .is_some_and(|reason| reason != "aborted_streaming" && reason != "aborted_tools")
    {
        return false;
    }
    match string(frame, "subtype") {
        // A named abort is cut short whatever it stopped for.
        "success" => {
            frame["is_error"] != true
                && (frame["stop_reason"] == "tool_use" || frame.get("terminal_reason").is_some())
        }
        // Without an abort named, only Claude Code's own diagnostics say
        // nothing else went wrong.
        "error_during_execution" => {
            let diagnostics = frame["errors"].as_array().is_some_and(|errors| {
                errors.iter().all(|error| {
                    error
                        .as_str()
                        .is_some_and(|error| error.starts_with("[ede_diagnostic]"))
                })
            });
            match frame.get("terminal_reason") {
                Some(_) => frame["errors"].is_null() || diagnostics,
                None => diagnostics && !frame["errors"].as_array().is_some_and(Vec::is_empty),
            }
        }
        _ => false,
    }
}

/// Whether a failed result is the call being refused or cut short rather
/// than failing: the person declined it, or it was interrupted before it
/// finished. Claude Code reports both as an error, in fixed wording. A
/// permission rule or mode blocking the call is `blocked_by_permissions`,
/// kept apart so that a stop's record never settles such a call as stopped.
pub(super) fn refusal(text: &str, structured: &Value) -> Option<ToolStatus> {
    let text = text.trim_start();
    if text.starts_with("The user doesn't want to proceed with this tool use") {
        Some(ToolStatus::Denied)
    } else if structured["interrupted"].as_bool() == Some(true)
        || text.starts_with("<error>Command was aborted before completion")
        || text.starts_with("[Request interrupted by user")
        || text.starts_with("[Tool call interrupted")
    {
        Some(ToolStatus::Stopped)
    } else {
        None
    }
}

/// Whether a failed result is Claude Code's permission check refusing the
/// call, by a rule or the permission mode, rather than the person: "Permission
/// to use Bash has been denied ...". The wording names a tool, a single word
/// such as `Edit` or `mcp__forge__open`, so a tool's own error that reads
/// alike, such as "Permission to use repository foo has been denied", is not
/// taken for a block.
pub(super) fn blocked_by_permissions(text: &str) -> bool {
    let text = text.trim_start();
    text.strip_prefix("<tool_use_error>")
        .unwrap_or(text)
        .strip_prefix("Permission to use ")
        .and_then(|rest| rest.split_once(" has been denied"))
        .is_some_and(|(tool, _)| !tool.is_empty() && !tool.contains(char::is_whitespace))
}

/// Whether a failed Agent result is Claude Code refusing to start the agent,
/// in the words it has for each reason, rather than an agent that ran and
/// failed. Read only where nothing better says whether one ran: other words
/// are no refusal.
pub(super) fn refused_agent_start(text: &str) -> bool {
    let text = text.trim_start();
    if blocked_by_permissions(text) {
        return true;
    }
    let text = text.strip_prefix("<tool_use_error>").unwrap_or(text);
    [
        "InputValidationError",
        "No such tool available",
        "Concurrent subagent limit reached",
        "Subagent nesting limit reached",
        "Subagent spawn denied by a plugin",
        "Cannot run the agent in another directory",
    ]
    .iter()
    .any(|refusal| text.starts_with(refusal))
        || text
            .strip_prefix("Agent type '")
            .and_then(|rest| rest.split_once("' "))
            .is_some_and(|(_, why)| {
                why.starts_with("not found")
                    || why.starts_with("has been denied by permission rule")
            })
}

/// The harness's complete terminal outcome, excluding its quoted subject.
pub(super) fn background_command_outcome(summary: &str) -> Option<&str> {
    let rest = summary.strip_prefix("Background command ")?.trim();
    let terminal = |outcome: &str| {
        matches!(
            outcome,
            "completed"
                | "failed"
                | "was stopped"
                | "was stopped because the system is running low on memory"
                | "was stopped after reaching its background time limit"
        ) || background_outcome_exit_code(outcome).is_some()
    };
    let Some(quoted) = rest.strip_prefix('"') else {
        return terminal(rest).then_some(rest);
    };
    quoted.rmatch_indices('"').find_map(|(at, _)| {
        let outcome = quoted[at + 1..].trim();
        terminal(outcome).then_some(outcome)
    })
}

/// Parse the whole exit clause so a quoted phrase in an explanation cannot
/// become the terminal outcome. Parentheses inside quotes are literal output.
pub(super) fn background_outcome_exit_code(outcome: &str) -> Option<i32> {
    if let Some(code) = outcome.strip_prefix("failed with exit code ") {
        return code.parse().ok();
    }
    let clause = outcome
        .strip_prefix("completed (exit code ")
        .or_else(|| outcome.strip_prefix("failed (exit code "))?
        .strip_suffix(')')?;
    let (code, explanation) = clause.split_once(": ").unwrap_or((clause, ""));
    let code = code.parse().ok()?;
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    for character in explanation.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (depth == 0 && !quoted && !escaped).then_some(code)
}

/// The exit status in the outcome, never a phrase inside the command itself.
pub(super) fn summary_exit_code(summary: &str) -> Option<i32> {
    background_outcome_exit_code(background_command_outcome(summary)?)
}

pub(super) fn image_content(block: &Value) -> ItemContent {
    let source = &block["source"];
    let path = match string(source, "type") {
        "base64"
            if matches!(
                string(source, "media_type"),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) =>
        {
            format!(
                "data:{};base64,{}",
                string(source, "media_type"),
                string(source, "data")
            )
        }
        "url" => string(source, "url").to_owned(),
        _ => String::new(),
    };
    ItemContent::Image {
        reference: None,
        path,
        description: String::new(),
        steered: false,
    }
}
pub(super) fn content_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        s.into()
    } else if let Some(blocks) = value.as_array() {
        blocks
            .iter()
            .map(|b| {
                if matches!(string(b, "type"), "image" | "document") {
                    format!("[{} attachment]", string(b, "type"))
                } else if string(b, "type") == "tool_reference" {
                    // A tool search answers with the tools it loaded.
                    string(b, "tool_name").to_owned()
                } else {
                    b.as_str()
                        .or_else(|| b["text"].as_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| b.to_string())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else if value.is_null() {
        String::new()
    } else {
        value.to_string()
    }
}
// Question and option strings are provider-authored text, not attachment
// descriptors. Preserve them verbatim: they also serve as answer-map keys.
// A filename or shell pattern in a question does not authorize a file read.
pub(super) fn question_fields(input: &Value) -> Result<Vec<Field>, String> {
    let questions = input["questions"]
        .as_array()
        .ok_or("Claude AskUserQuestion has no questions array")?;
    if questions.is_empty() || questions.len() > 4 {
        return Err("Claude AskUserQuestion has an invalid question count".into());
    }
    let mut fields = Vec::<Field>::new();
    for question in questions {
        let text = required(question, "question")?;
        if fields.iter().any(|f| f.id == text) {
            return Err("Claude AskUserQuestion has duplicate question keys".into());
        }
        let choices = question["options"]
            .as_array()
            .ok_or("Claude question is missing options")?
            .iter()
            .map(|o| {
                Ok(Choice {
                    id: required(o, "label")?.into(),
                    label: required(o, "label")?.into(),
                    description: string(o, "description").into(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if !(2..=4).contains(&choices.len()) {
            return Err("Claude question must have two to four options".into());
        }
        fields.push(Field {
            id: text.into(),
            // The chip-sized header ("Report") names the question as Codex's
            // does; the question itself is what the reader answers.
            label: string(question, "header").into(),
            description: text.into(),
            choices,
            multiple: question["multiSelect"].as_bool().unwrap_or(false),
            secret: false,
            initial: String::new(),
            // Claude Code offers every AskUserQuestion an answer of the
            // reader's own beside its options.
            choices_only: false,
        });
    }
    Ok(fields)
}
/// How Claude is given one attached file.
pub(super) enum Route {
    /// As a content block of the prompt.
    Inline(Value),
    /// By its absolute path, which the agent opens with its own tools.
    Path,
}

/// `bytes`, an image larger than [`INLINE_IMAGE_SIDE`] on a side, turned
/// upright as its EXIF orientation says and scaled to fit within it: as PNG
/// where that is within [`MAX_IMAGE`], otherwise as JPEG. An animated image
/// keeps its first frame. `None` where it doesn't decode or still doesn't
/// fit.
pub(super) fn scaled_to_fit(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    // Area sampling, as the transcript's previews scale, is fast and sharp
    // enough for a downscale of this size.
    let image = image.thumbnail(INLINE_IMAGE_SIDE, INLINE_IMAGE_SIDE);
    let encode = |image: &image::DynamicImage, format| {
        let mut encoded = std::io::Cursor::new(Vec::new());
        image.write_to(&mut encoded, format).ok()?;
        let encoded = encoded.into_inner();
        (encoded.len() as u64 <= MAX_IMAGE).then_some(encoded)
    };
    encode(&image, image::ImageFormat::Png)
        .map(|png| ("image/png", png))
        .or_else(|| {
            let opaque = image::DynamicImage::ImageRgb8(image.to_rgb8());
            encode(&opaque, image::ImageFormat::Jpeg).map(|jpeg| ("image/jpeg", jpeg))
        })
}

/// A conservative bound on the document title Claude's API takes.
pub(super) const MAX_DOCUMENT_TITLE: usize = 500;

/// A document's title: its absolute path, or its name where the path is
/// longer than Claude takes, which keeps the request valid at the cost of
/// the transcript's chip opening it.
pub(super) fn document_title(path: &Path) -> String {
    let full = path.to_string_lossy();
    if full.chars().count() <= MAX_DOCUMENT_TITLE {
        return full.into_owned();
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.chars().take(MAX_DOCUMENT_TITLE).collect()
}

/// Inline what Claude's API takes as a content block, within its limits: an
/// image, a PDF or a short UTF-8 text file. Any other file, a spreadsheet or
/// an archive or a larger document, goes by its path, as it would for a
/// person pointing Claude Code at it in a terminal.
pub(super) fn attachment_block(path: &Path) -> Result<Route, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Cannot open attachment {}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err(format!("{} is not a file to attach", path.display()));
    }
    let size = metadata.len();
    let mut file = file;
    let mut head = Vec::with_capacity(12);
    (&mut file)
        .take(12)
        .read_to_end(&mut head)
        .map_err(|e| e.to_string())?;
    let media = if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    };
    let pdf = head.starts_with(b"%PDF-");
    let limit = match (media, pdf) {
        (Some(_), _) => MAX_IMAGE,
        (None, true) => MAX_INLINE_PDF,
        (None, false) => MAX_INLINE_TEXT,
    };
    if size == 0 || size > limit {
        return Ok(Route::Path);
    }
    // The file may have grown since its size was read; one that outgrew its
    // limit goes by path too.
    let mut bytes = head;
    bytes.reserve(size as usize);
    file.take(limit + 1 - bytes.len() as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Ok(Route::Path);
    }
    let encoded = || base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Route::Inline(match (media, pdf) {
        // An image whose header doesn't read, or that is larger than Claude
        // takes, would fail this request and every later one.
        (Some(_), _) => {
            match super::super::file_references::image_type(&bytes, INLINE_IMAGE_SIDE) {
                Some(media) => {
                    json!({"type":"image", "source":{"type":"base64", "media_type":media, "data":encoded()}})
                }
                None => match super::super::file_references::image_type(&bytes, MAX_IMAGE_SIDE)
                    .and_then(|_| scaled_to_fit(&bytes))
                {
                    Some((media, scaled)) => {
                        let data = base64::engine::general_purpose::STANDARD.encode(scaled);
                        json!({"type":"image", "source":{"type":"base64", "media_type":media, "data":data}})
                    }
                    None => return Ok(Route::Path),
                },
            }
        }
        // A document is titled with its absolute path: the agent knows
        // where the file is, and the transcript's chip can open it.
        (None, true) => {
            json!({"type":"document", "title":document_title(path), "source":{"type":"base64", "media_type":"application/pdf", "data":encoded()}})
        }
        // Text has no NUL; a binary file can still be valid UTF-8.
        (None, false) => match std::str::from_utf8(&bytes) {
            Ok(text) if !text.contains('\0') => {
                json!({"type":"document", "title":document_title(path), "source":{"type":"text", "media_type":"text/plain", "data":text}})
            }
            _ => return Ok(Route::Path),
        },
    }))
}

pub(super) fn cacheable_tool_input(input: &Value) -> Result<bool, String> {
    Ok(input.is_object() && encoded_len(input)? <= chat::PermissionDenial::INPUT_LIMIT)
}

/// Count encoded bytes without allocating another copy of a large attachment.
pub(super) fn encoded_len(value: &impl serde::Serialize) -> Result<usize, String> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 >= MAX_PAYLOAD {
                return Err(std::io::Error::other(
                    "Claude serialized payload must be smaller than 30 MiB",
                ));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_err(|e| e.to_string())?;
    Ok(counter.0)
}
