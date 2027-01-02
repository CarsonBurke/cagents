//! What Oh My Pi, or another agent, puts into a conversation beside the
//! reader's words and the agent's.
//!
//! OMP keeps these in the transcript as messages of their own roles, worded
//! for the model: a finished subagent's answer comes inside a
//! `<system-notice>` that tells the model to go on, and a message from
//! another agent inside `<irc>` with how to answer it. The same record says
//! apart, in `details`, what a reader wants to know. A kind this doesn't know
//! keeps its text, which an extension may have written for the reader.
use super::*;
use crate::chat::{
    DeliveryKind,
    omp_task_result::{TaskResult, relayed},
};

/// The id OMP gives the agent a conversation belongs to.
const MAIN_AGENT: &str = "Main";
/// How much of an opened notice's first line its row shows.
const HEADING_BYTES: usize = 160;

fn item(id: String, role: Role, content: ItemContent) -> Item {
    Item {
        id,
        role,
        content,
        started_at: None,
        at: None,
    }
}

pub(super) fn notice(id: String, summary: impl Into<String>, body: impl Into<String>) -> Item {
    item(
        id,
        Role::System,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body: body.into(),
        },
    )
}

/// `message` as a notice headed by its first line, with the rest under it.
/// One too long for a row is kept whole beneath its start.
pub(super) fn headed(message: &str) -> (String, &str) {
    let message = message.trim();
    let (first, rest) = message
        .split_once(['\r', '\n'])
        .map_or((message, ""), |(first, rest)| (first, rest.trim_start()));
    if first.len() > HEADING_BYTES {
        let start = &first[..first.floor_char_boundary(HEADING_BYTES)];
        (format!("{start}…"), message)
    } else {
        (first.to_owned(), rest)
    }
}

/// Where OMP replaced the conversation so far with `summary`.
pub(super) fn compacted(id: String, summary: &str) -> Item {
    notice(id, crate::chat::COMPACTED_NOTICE, summary.trim())
}

/// A message another agent sent, which its sender is named by twice: OMP's
/// name for an agent is both its address and fit to be read.
fn message(id: String, from: &str, body: &str) -> Item {
    let (from, sender) = match from {
        MAIN_AGENT => ("the main conversation", ""),
        agent => (agent, agent),
    };
    item(
        id,
        Role::System,
        ItemContent::Delivery {
            kind: DeliveryKind::Message,
            from: from.into(),
            sender: sender.into(),
            summary: String::new(),
            body: body.trim().into(),
        },
    )
}

/// The items of a `message` that neither the reader nor the agent wrote as
/// its content reads, or `None` for one that is what it says.
pub(super) fn items(message: &Value, key: &str) -> Option<Vec<Item>> {
    match text(message, "role") {
        // Instructions OMP adds for the model.
        "developer" => Some(Vec::new()),
        "compactionSummary" => Some(vec![compacted(
            format!("{key}:0"),
            text(message, "summary"),
        )]),
        "branchSummary" => Some(vec![notice(
            format!("{key}:0"),
            "Summary of the branch left behind",
            text(message, "summary").trim(),
        )]),
        // Named by `earlier`: OMP records a cleared context, but no message.
        "resetBoundary" => Some(vec![notice(format!("{key}:0"), "Context cleared", "")]),
        "bashExecution" => Some(vec![execution(message, key, "command")]),
        "pythonExecution" => Some(vec![execution(message, key, "code")]),
        "user" if message["attribution"] == "agent" => {
            let content = content_text(&message["content"]);
            let first = format!("{key}:0");
            if let Some((from, body)) = parent_message(&content) {
                return Some(vec![self::message(first, from, body)]);
            }
            // However it is worded, the record says that the reader didn't
            // write it.
            let mut items = Vec::new();
            if !content.trim().is_empty() {
                items.push(self::message(first, "", &content));
            }
            items.extend(images(&message["content"], key));
            Some(items)
        }
        // OMP shows neither kind unless it says so.
        "custom" | "hookMessage" if message["display"] == false => Some(Vec::new()),
        "custom" | "hookMessage" => custom(message, key),
        _ => None,
    }
}

/// A command the reader ran in Oh My Pi's own terminal with `!`.
fn execution(message: &Value, key: &str, source: &str) -> Item {
    let exit = message["exitCode"].as_i64();
    let status = if message["cancelled"] == true {
        ToolStatus::Stopped
    } else if exit.is_some_and(|code| code != 0) {
        ToolStatus::Failed
    } else {
        ToolStatus::Succeeded
    };
    let call = Call {
        command: text(message, source).into(),
        working_directory: String::new(),
        action: CommandAction::Run,
    };
    item(
        format!("{key}:0"),
        Role::Assistant,
        call.item(status, text(message, "output").into(), message),
    )
}

/// The sender and words of a message that reached a busy subagent from the
/// agent that started it, which OMP steers in as a prompt.
fn parent_message(content: &str) -> Option<(&str, &str)> {
    let content = content
        .strip_prefix("[Wait interrupted by message]")
        .unwrap_or(content)
        .trim_start();
    let (tag, rest) = content.strip_prefix("<irc ")?.split_once('>')?;
    let from = tag
        .split_once("agent=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map_or(MAIN_AGENT, |(agent, _)| agent);
    let body = rest.trim_end().strip_suffix("</irc>")?;
    Some((from, body))
}

fn custom(message: &Value, key: &str) -> Option<Vec<Item>> {
    let details = &message["details"];
    let one = |item: Item| Some(vec![item]);
    let first = || format!("{key}:0");
    match text(message, "customType") {
        "async-result" => {
            let content = content_text(&message["content"]);
            let jobs = details["jobs"].as_array().filter(|jobs| !jobs.is_empty())?;
            let results = job_results(&content, jobs)?;
            let mut items: Vec<Item> = jobs
                .iter()
                .zip(results)
                .enumerate()
                .map(|(index, (job, result))| finished_job(format!("{key}:{index}"), job, result))
                .collect();
            items.extend(images(&message["content"], key));
            Some(items)
        }
        "irc:incoming" if details["message"].is_string() => one(self::message(
            first(),
            text(details, "from"),
            &relayed(text(details, "message")),
        )),
        "irc:autoreply" if details["body"].is_string() => one(notice(
            first(),
            format!("Answered {} while at work", text(details, "to")),
            text(details, "body"),
        )),
        // A skill the reader ran: the record holds the whole skill, and what
        // they typed is told apart.
        "skill-prompt" if message["attribution"] != "agent" => {
            let name = Some(text(details, "name")).filter(|name| !name.is_empty())?;
            let typed = match details["prompt"].as_str() {
                Some(prompt) => prompt.to_owned(),
                None => format!("/skill:{name} {}", text(details, "args"))
                    .trim_end()
                    .to_owned(),
            };
            let mut items = vec![item(
                first(),
                Role::User,
                ItemContent::Text {
                    text: typed,
                    thinking: false,
                    phase: Phase::Final,
                },
            )];
            attached_files(&mut items);
            items.extend(
                images(&message["content"], key)
                    .into_iter()
                    .map(|mut image| {
                        image.role = Role::User;
                        if let ItemContent::Image { description, .. } = &mut image.content {
                            description.clear();
                        }
                        image
                    }),
            );
            Some(items)
        }
        "advisor" => {
            let notes = details["notes"]
                .as_array()
                .filter(|notes| !notes.is_empty())?;
            Some(
                notes
                    .iter()
                    .enumerate()
                    .map(|(index, note)| {
                        let advisor = match text(note, "advisor") {
                            "" => "the advisor",
                            name => name,
                        };
                        let mut item =
                            self::message(format!("{key}:{index}"), advisor, text(note, "note"));
                        // An advisor is no agent to be found among the others.
                        if let ItemContent::Delivery { sender, .. } = &mut item.content {
                            sender.clear();
                        }
                        item
                    })
                    .collect(),
            )
        }
        "launch-completion" => {
            let daemons = details["daemons"]
                .as_array()
                .filter(|all| !all.is_empty())?;
            Some(
                daemons
                    .iter()
                    .enumerate()
                    .map(|(index, daemon)| {
                        let outcome = match daemon["exitCode"].as_i64() {
                            Some(0) => "finished".into(),
                            Some(code) => format!("failed (exit {code})"),
                            None if daemon["state"] == "failed" => "failed".into(),
                            None => "stopped".into(),
                        };
                        let name = text(daemon, "name");
                        notice(format!("{key}:{index}"), format!("{name} · {outcome}"), "")
                    })
                    .collect(),
            )
        }
        "lsp-late-diagnostic" => {
            let files = details["files"]
                .as_array()
                .filter(|files| !files.is_empty())?;
            let summary = match files.as_slice() {
                [file] => {
                    let path = std::path::Path::new(text(file, "path"));
                    let name = path.file_name().map(|name| name.to_string_lossy());
                    format!("New diagnostics in {}", name.unwrap_or_default())
                }
                files => format!("New diagnostics in {} files", files.len()),
            };
            let body = files
                .iter()
                .map(|file| {
                    let lines = file["messages"].as_array().into_iter().flatten();
                    std::iter::once(text(file, "path"))
                        .chain(lines.filter_map(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            one(notice(first(), summary, body))
        }
        _ => None,
    }
}

/// What each of `jobs` came back with, from the one message that hands the
/// agent all of them. `None` where the message is not laid out as expected.
fn job_results<'a>(content: &'a str, jobs: &[Value]) -> Option<Vec<&'a str>> {
    let content = content
        .trim()
        .strip_prefix("<system-notice>")?
        .strip_suffix("</system-notice>")?
        .trim_start();
    // The first paragraph tells the model what the rest is.
    let (_, content) = content.split_once("\n\n")?;
    if jobs.len() == 1 {
        return Some(vec![content.trim()]);
    }
    let mut results = Vec::with_capacity(jobs.len());
    let mut rest = content;
    for (index, job) in jobs.iter().enumerate() {
        let heading = job_heading(job);
        // A result can quote another job's heading, so only one that starts
        // a line, in the order the jobs come in, is one.
        let start = if index == 0 {
            rest.starts_with(&heading).then_some(0)?
        } else {
            rest.find(&format!("\n{heading}"))? + 1
        };
        if index > 0 {
            results.push(rest[..start].trim());
        }
        rest = &rest[start + heading.len()..];
    }
    results.push(rest.trim());
    Some(results)
}

fn job_heading(job: &Value) -> String {
    match text(job, "label") {
        "" => format!("── Job {} ──\n", text(job, "jobId")),
        label => format!("── Job {} ({label}) ──\n", text(job, "jobId")),
    }
}

fn finished_job(id: String, job: &Value, result: &str) -> Item {
    if job["type"] == "bash" {
        return finished_command(id, text(job, "label"), result);
    }
    let agent = text(job, "jobId");
    let (kind, summary, body) = match TaskResult::read(result) {
        Some(task) => {
            let outcome = task.outcome.did();
            let kind = if task.body.is_empty() {
                DeliveryKind::Notice
            } else {
                DeliveryKind::Report
            };
            (kind, format!("Agent \"{agent}\" {outcome}"), task.body)
        }
        None => (DeliveryKind::Report, String::new(), result.to_owned()),
    };
    item(
        id,
        Role::System,
        ItemContent::Delivery {
            kind,
            from: String::new(),
            sender: agent.into(),
            summary,
            body,
        },
    )
}

fn finished_command(id: String, command: &str, result: &str) -> Item {
    // OMP ends the output with how the command did, where it did not go
    // through; a stop can head it.
    let last = result.lines().next_back().unwrap_or_default().trim();
    let exit = last
        .strip_prefix("Command exited with code ")
        .and_then(|code| code.parse::<i32>().ok());
    let marked = |mark: &str| result.starts_with(mark) || last.starts_with(mark);
    let outcome = if let Some(code) = exit {
        format!("failed (exit {code})")
    } else if marked("[Command cancelled]")
        || marked("[Command aborted]")
        || last == "Command aborted"
    {
        "stopped".into()
    } else if marked("[Command timed out") || last.starts_with("Command timed out") {
        "failed".into()
    } else {
        "finished".into()
    };
    let body = [command, result]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    notice(id, format!("Background command {outcome}"), body)
}

/// The pictures among `content`, as items named after `owner`.
pub(super) fn images(content: &Value, owner: &str) -> Vec<Item> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| text(block, "type") == "image" && !text(block, "data").is_empty())
        .enumerate()
        .map(|(index, block)| {
            item(
                format!("{owner}/image/{index}"),
                Role::Assistant,
                ItemContent::Image {
                    reference: None,
                    path: format!(
                        "data:{};base64,{}",
                        text(block, "mimeType"),
                        text(block, "data")
                    ),
                    description: "Tool image".into(),
                    steered: false,
                },
            )
        })
        .collect()
}

/// OMP's to-do list, its phases one after another. What it gave up on is no
/// longer to be done, and what is blocked is not yet at work.
pub(super) fn plan(phases: &Value) -> Option<Vec<chat::PlanStep>> {
    Some(
        phases
            .as_array()?
            .iter()
            .flat_map(|phase| phase["tasks"].as_array().into_iter().flatten())
            .filter(|task| task["status"] != "abandoned")
            .map(|task| chat::PlanStep {
                text: text(task, "content").into(),
                status: match text(task, "status") {
                    "in_progress" => chat::PlanState::Active,
                    "completed" => chat::PlanState::Done,
                    _ => chat::PlanState::Pending,
                },
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn received(adapter: &mut Omp, message: Value) -> Vec<Item> {
        let frame = json!({"type":"message_end","message":message});
        shown(adapter.receive(frame).unwrap())
    }
    fn shown(step: Step) -> Vec<Item> {
        step.events
            .into_iter()
            .filter_map(|event| match event {
                Event::Item(item) => Some(item),
                _ => None,
            })
            .collect()
    }
    fn delivery(item: &Item) -> (DeliveryKind, &str, &str, &str, &str) {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            panic!("{item:?}")
        };
        (*kind, from, sender, summary, body)
    }
    fn plans(step: &Step) -> Vec<Vec<(&str, chat::PlanState)>> {
        step.events
            .iter()
            .filter_map(|event| match event {
                Event::Plan { steps } => Some(
                    steps
                        .iter()
                        .map(|step| (step.text.as_str(), step.status))
                        .collect(),
                ),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn finished_background_work_reads_as_reports_rather_than_what_the_model_was_told() {
        use DeliveryKind::{Notice, Report};
        let task = |id: &str, status: &str, body: &str| {
            format!(
                "<task-result id=\"{id}\" agent=\"task\" status=\"{status}\" duration=\"9s\">\n\
                 <output>\n{body}\n</output>\n</task-result>"
            )
        };
        let content = format!(
            "<system-notice>\n4 background jobs have completed. Resume your work using the \
             results below.\n\n── Job Parser (Parser) ──\n{}\n── Job bg_1 (cargo test\n--lib) ──\n\
             2 failed\n\nCommand exited with code 101\n── Job Lint (Lint) ──\n{}\n\
             ── Job bg_2 (true) ──\nWall time: 1s\n</system-notice>",
            task(
                "Parser",
                "completed",
                "It **parses**.\n\n── Job bg_1 (quoted) ──"
            ),
            task("Lint", "failed (exit 1)", "(no output)"),
        );
        let message = json!({
        "role":"custom","customType":"async-result","display":true,"attribution":"agent",
        "timestamp":1,"content":content,"details":{"jobs":[
            {"jobId":"Parser","type":"task","label":"Parser"},
            {"jobId":"bg_1","type":"bash","label":"cargo test\n--lib"},
            {"jobId":"Lint","type":"task","label":"Lint"},
            {"jobId":"bg_2","type":"bash","label":"true"},
        ]}});
        let items = received(&mut Omp::default(), message);
        assert_eq!(
            items.iter().map(delivery).collect::<Vec<_>>(),
            [
                (
                    Report,
                    "",
                    "Parser",
                    "Agent \"Parser\" finished",
                    "It **parses**.\n\n── Job bg_1 (quoted) ──"
                ),
                (
                    Notice,
                    "",
                    "",
                    "Background command failed (exit 101)",
                    "cargo test\n--lib\n\n2 failed\n\nCommand exited with code 101"
                ),
                (Notice, "", "Lint", "Agent \"Lint\" failed", ""),
                (
                    Notice,
                    "",
                    "",
                    "Background command finished",
                    "true\n\nWall time: 1s"
                ),
            ]
        );
        let ids: std::collections::HashSet<_> = items.iter().map(|item| &item.id).collect();
        assert_eq!(ids.len(), 4);

        let one = json!({
            "role":"custom","customType":"async-result","display":true,"timestamp":2,
            "content":format!("<system-notice>\nBackground job Parser has completed. Resume your \
                work using the result below.\n\n{}\n</system-notice>", task("Parser", "completed", "Yes")),
            "details":{"jobs":[{"jobId":"Parser","type":"task","label":"Parser"}]}});
        assert_eq!(
            delivery(&received(&mut Omp::default(), one)[0]),
            (Report, "", "Parser", "Agent \"Parser\" finished", "Yes")
        );
    }

    #[test]
    fn messages_between_agents_read_as_what_was_said_and_by_whom() {
        use DeliveryKind::Message;
        let mut adapter = Omp::default();
        let sibling = json!({
            "role":"custom","customType":"irc:incoming","display":true,"timestamp":1,
            "content":"<irc>\nIncoming IRC message from agent `Lint`:\n\nDone?\n\nReply via `hub`\n</irc>",
            "details":{"id":"a1","from":"Lint","message":"Done?"}});
        assert_eq!(
            delivery(&received(&mut adapter, sibling)[0]),
            (Message, "Lint", "Lint", "", "Done?")
        );
        // The agent that started this one steers it as the reader would.
        let parent = json!({
            "role":"user","attribution":"agent","steering":true,"timestamp":2,"content":[{"type":"text",
            "text":"[Wait interrupted by message]\n<irc from=\"parent\" agent=\"Main\">\nStop at **3**\n</irc>"}]});
        let items = received(&mut adapter, parent);
        assert_eq!(
            delivery(&items[0]),
            (Message, "the main conversation", "", "", "Stop at **3**")
        );
        assert_eq!(items[0].role, Role::System);
        // One in no form known here read as the reader's before.
        for content in [
            json!("<irc agent=\"Main\">You may push."),
            json!([{"type":"text","text":"<irc agent=\"Main\">You may push."}]),
        ] {
            let unread =
                json!({"role":"user","attribution":"agent","timestamp":2,"content":content});
            let items = received(&mut adapter, unread);
            assert_eq!(
                delivery(&items[0]),
                (Message, "", "", "", "<irc agent=\"Main\">You may push.")
            );
            assert!(items.iter().all(|item| item.role == Role::System));
        }
        // The reader may write the same markup.
        let typed = json!({"role":"user","timestamp":3,
            "content":"<irc from=\"parent\" agent=\"Main\">\nx\n</irc>"});
        assert_eq!(received(&mut adapter, typed)[0].role, Role::User);
    }

    #[test]
    fn what_oh_my_pi_tells_only_the_model_is_not_shown() {
        let mut adapter = Omp::default();
        for message in [
            json!({"role":"developer","timestamp":1,"content":[{"type":"text","text":"Rules"}]}),
            json!({"role":"custom","customType":"todo-error-reminder","display":false,
                "timestamp":2,"content":"<system-reminder>"}),
            json!({"role":"hookMessage","customType":"x","display":false,"timestamp":3,"content":"y"}),
        ] {
            assert!(received(&mut adapter, message).is_empty());
        }
        // One an extension shows keeps its words.
        let shown = json!({"role":"custom","customType":"mine","display":true,"timestamp":4,
            "content":"Deployed"});
        assert!(
            matches!(&received(&mut adapter, shown)[0].content, ItemContent::Text { text, .. } if text == "Deployed")
        );
    }

    #[test]
    fn a_skill_the_reader_ran_shows_what_they_typed() {
        let skill = |details: Value| {
            let message = json!({"role":"custom","customType":"skill-prompt","display":true,
                "attribution":"user","timestamp":1,"content":"# The whole skill","details":details});
            let items = received(&mut Omp::default(), message);
            assert_eq!((items.len(), items[0].role), (1, Role::User));
            match &items[0].content {
                ItemContent::Text { text, .. } => text.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            skill(json!({"name":"review","path":"/s","args":"the parser"})),
            "/skill:review the parser"
        );
        assert_eq!(skill(json!({"name":"review"})), "/skill:review");
        assert_eq!(
            skill(json!({"name":"review","prompt":"Please /skill:review this"})),
            "Please /skill:review this"
        );
        let pictured = json!({"role":"custom","customType":"skill-prompt","display":true,
            "attribution":"user","timestamp":1,"details":{"name":"review"},"content":[
            {"type":"text","text":"# The whole skill"},
            {"type":"image","mimeType":"image/png","data":"iVBO"}]});
        let items = received(&mut Omp::default(), pictured);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].role, Role::User);
        assert!(matches!(items[1].content, ItemContent::Image { .. }));
    }

    #[test]
    fn compaction_is_marked_live_and_after_reopening() {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let marks = |items: Vec<Item>| {
            items
                .iter()
                .map(|item| (delivery(item).3.to_owned(), delivery(item).4.to_owned()))
                .collect::<Vec<_>>()
        };
        let mark = [("Context compacted".to_owned(), "So far".to_owned())];
        let saved =
            json!({"role":"compactionSummary","summary":"So far","tokensBefore":9,"timestamp":1});
        assert_eq!(marks(received(&mut adapter, saved)), mark);
        let mut end = |frame: Value| {
            adapter
                .receive(json!({"type":"auto_compaction_start"}))
                .unwrap();
            marks(shown(adapter.receive(frame).unwrap()))
        };
        assert_eq!(
            end(
                json!({"type":"auto_compaction_end","aborted":false,"willRetry":false,
                "result":{"summary":"So far","tokensBefore":9}})
            ),
            mark
        );
        assert!(
            end(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false})).is_empty()
        );
        assert_eq!(
            end(
                json!({"type":"auto_compaction_end","aborted":false,"willRetry":false,
                "errorMessage":"No summary came back"})
            ),
            [(
                "Couldn't compact the context".to_owned(),
                "No summary came back".to_owned()
            )]
        );
        // One the reader asked for answers its request instead.
        let request = adapter.command(Command::Compact).unwrap().writes[0].clone();
        let reply = adapter
            .receive(json!({"type":"response","command":"compact","success":true,
                "id":request["id"],"data":{"summary":"So far","tokensBefore":9}}))
            .unwrap();
        assert_eq!(marks(shown(reply)), mark);
    }

    #[test]
    fn the_to_do_list_is_the_conversations_plan() {
        use chat::PlanState::{Active, Done, Pending};
        let mut adapter = Omp::default();
        let phases = json!([
            {"name":"Read","tasks":[{"content":"Parse","status":"completed"},
                {"content":"Guess","status":"abandoned"}]},
            {"name":"Write","tasks":[{"content":"Fix","status":"in_progress"},
                {"content":"Ship","status":"blocked","blocker":"Review"}]},
        ]);
        let end = json!({"type":"tool_execution_end","toolCallId":"1","toolName":"todo",
            "isError":false,"result":{"content":[{"type":"text","text":"ok"}],
            "details":{"op":"start","phases":phases}}});
        let step = adapter.receive(end.clone()).unwrap();
        assert_eq!(
            plans(&step),
            [[("Parse", Done), ("Fix", Active), ("Ship", Pending)]]
        );
        assert!(plans(&adapter.receive(end).unwrap()).is_empty());

        // Reopened, the list comes with the conversation's state, and goes
        // when Oh My Pi clears it.
        let state = |adapter: &mut Omp, phases: Value| {
            let request = adapter.request("get_state");
            adapter
                .receive(
                    json!({"type":"response","command":"get_state","success":true,
                    "id":request["id"],"data":{"sessionId":"s","todoPhases":phases}}),
                )
                .unwrap()
        };
        let mut reopened = Omp::default();
        let done = json!([{"name":"Read","tasks":[{"content":"Parse","status":"completed"}]}]);
        assert!(plans(&state(&mut reopened, done)).is_empty());
        let step = state(&mut reopened, phases);
        assert_eq!(plans(&step)[0].len(), 3);
        assert_eq!(plans(&state(&mut reopened, json!([]))), [Vec::new()]);
    }

    #[test]
    fn retries_and_warnings_are_told_and_one_round_keeps_one_row() {
        let mut adapter = Omp::default();
        let mut retry = |attempt: u64| {
            let frame = json!({"type":"auto_retry_start","attempt":attempt,"maxAttempts":5,
                "delayMs":2000,"errorMessage":"529 overloaded"});
            shown(adapter.receive(frame).unwrap()).remove(0)
        };
        let (first, second, later) = (retry(1), retry(2), retry(1));
        assert_eq!(
            delivery(&second).3,
            "The model didn't answer · retry 2 of 5"
        );
        assert_eq!(delivery(&second).4, "529 overloaded");
        assert!(crate::chat::is_retry_notice(&second));
        assert_eq!(first.id, second.id);
        assert_ne!(first.id, later.id);
        // Stopping the wait leaves nothing else to say what it was for.
        let stopped = json!({"type":"auto_retry_end","success":false,"attempt":1,
            "finalError":"Retry cancelled"});
        assert!(adapter.receive(stopped).unwrap().events.is_empty());
        // Its last attempt failed: the reply's own failure says why.
        let ended = |success: bool| json!({"type":"auto_retry_end","success":success,"attempt":1});
        assert_eq!(
            adapter.receive(ended(false)).unwrap().events,
            [Event::ItemsRemoved {
                ids: vec![later.id]
            }]
        );
        assert!(adapter.receive(ended(true)).unwrap().events.is_empty());
        let mut notice = |level: &str| {
            let frame = json!({"type":"notice","level":level,"message":"Couldn't save\nDisk full"});
            shown(adapter.receive(frame).unwrap())
        };
        assert_eq!(delivery(&notice("error")[0]).3, "Couldn't save");
        assert_eq!(delivery(&notice("warning")[0]).4, "Disk full");
        assert!(notice("info").is_empty());
    }

    #[test]
    fn a_calls_preview_leaves_its_row_and_its_pictures_follow_it() {
        let mut adapter = Omp::default();
        let preview = json!({"type":"tool_stream_update","toolCallId":"1","toolName":"write",
            "update":{"lines":["x"]}});
        assert!(adapter.receive(preview).unwrap().events.is_empty());
        let content = json!([{"type":"text","text":"A chart"},
            {"type":"image","mimeType":"image/png","data":"iVBO"}]);
        let live = adapter
            .receive(
                json!({"type":"tool_execution_end","toolCallId":"1","toolName":"eval",
                "isError":false,"result":{"content":content}}),
            )
            .unwrap();
        let live = shown(live);
        assert_eq!(live.len(), 2);
        assert!(
            matches!(&live[1].content, ItemContent::Image { path, .. } if path == "data:image/png;base64,iVBO")
        );
        let saved = json!({"role":"toolResult","toolCallId":"1","toolName":"eval",
            "content":content,"timestamp":1});
        assert_eq!(received(&mut adapter, saved), live);
    }

    #[test]
    fn an_extension_takes_back_its_status_and_widget() {
        let mut adapter = Omp::default();
        let mut ask = |frame: Value| {
            let mut frame = frame;
            frame["type"] = "extension_ui_request".into();
            adapter.receive(frame).unwrap().events
        };
        let status = |events: Vec<Event>| match &events[0] {
            Event::Status { detail, .. } => detail.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            status(ask(
                json!({"method":"setStatus","statusKey":"x","statusText":"Indexing"})
            )),
            "Indexing"
        );
        assert_eq!(
            status(ask(json!({"method":"setStatus","statusKey":"x"}))),
            "Ready"
        );
        let shown = ask(json!({"method":"setWidget","widgetKey":"w","widgetLines":["1 left"]}));
        let Event::Item(item) = &shown[0] else {
            panic!("{shown:?}")
        };
        assert_eq!(
            ask(json!({"method":"setWidget","widgetKey":"w"})),
            [Event::ItemsRemoved {
                ids: vec![item.id.clone()]
            }]
        );
    }
}
