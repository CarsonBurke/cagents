use super::*;

/// A peer delivery as parsed, before its harness framing is removed.
#[derive(Default)]
pub(super) struct Peer {
    pub(super) from: String,
    pub(super) sender: String,
    pub(super) body: String,
}

impl Peer {
    /// The delivery with the framing the harness adds for the model removed.
    ///
    /// A hand-back opens with a paragraph telling the model the report is not
    /// the user's, then indents every line of the report so a forged frame
    /// inside it cannot sit at column zero. Neither is meant for a reader.
    pub(super) fn finish(mut self, handback: bool) -> ItemContent {
        // An unnamed subagent is addressed by its task ID alone.
        if self.from == self.sender {
            self.from.clear();
        }
        let (report, body) = match self.body.strip_prefix("[Subagent hand-back]") {
            Some(framed) => (
                true,
                framed.split_once('\n').map_or("", |(_, report)| report),
            ),
            None => (handback, self.body.as_str()),
        };
        let body = if report {
            body.lines()
                .map(|line| line.strip_prefix("  ").unwrap_or(line.trim_start()))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            body.to_owned()
        };
        // A teammate's task ID repeats its name; only an opaque one tells
        // two senders of the same name apart.
        let sender = if !self.sender.is_empty()
            && self.sender.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            self.sender
        } else {
            String::new()
        };
        ItemContent::Delivery {
            kind: if report {
                DeliveryKind::Report
            } else {
                DeliveryKind::Message
            },
            from: self.from,
            sender,
            summary: String::new(),
            body: body.trim().into(),
        }
    }
}

/// The value of attribute `name` among an element's `attributes`, with the
/// XML escapes the harness writes there undone.
pub(super) fn attribute(attributes: &str, name: &str) -> Option<String> {
    let pattern = format!(" {name}=\"");
    let start = attributes.find(&pattern)? + pattern.len();
    let end = attributes[start..].find('"')?;
    Some(decode_xml_text(&attributes[start..start + end]))
}

/// Parses an `<agent-message>` or `<cross-session-message>` element, which is
/// how the harness presents a peer's message to the model. A queued
/// hand-back has no preface. Whatever follows the closing tag is the
/// harness's advice to the model and is dropped.
pub(super) fn peer_envelope(content: &str) -> Option<Peer> {
    let content = without_preface(content);
    let (attributes, body) = ["agent-message", "cross-session-message"]
        .into_iter()
        .find_map(|tag| element(content, tag))
        .map(|(attributes, body, _)| (attributes, body))?;
    let from = attribute(attributes, "from").unwrap_or_default();
    Some(match attribute(attributes, "from-name") {
        Some(name) => Peer {
            from: name,
            sender: String::new(),
            body: body.into(),
        },
        None => Peer {
            from: from.clone(),
            sender: from,
            body: body.into(),
        },
    })
}

/// Parses the `<teammate-message>` elements an agent team's lead is sent,
/// one per message that arrived while it was busy.
///
/// A teammate going idle is announced the same way, as JSON. The final
/// message it carries is the teammate's report; an idle teammate with none
/// is only a notice.
pub(super) fn teammate_messages(content: &str) -> Vec<ItemContent> {
    let mut rest = without_preface(content);
    let mut deliveries = Vec::new();
    while let Some((attributes, body, after)) = element(rest.trim_start(), "teammate-message") {
        rest = after;
        let from = attribute(attributes, "teammate_id").unwrap_or_default();
        let summary = attribute(attributes, "summary").unwrap_or_default();
        let event = serde_json::from_str::<Value>(body)
            .ok()
            .filter(|event| string(event, "type") == "idle_notification");
        let Some(event) = event else {
            deliveries.push(ItemContent::Delivery {
                kind: DeliveryKind::Message,
                from,
                sender: String::new(),
                summary,
                body: body.trim().into(),
            });
            continue;
        };
        let result = string(&event, "result").trim();
        let failure = string(&event, "failureReason").trim();
        // The event's own `summary` previews the last message the teammate
        // sent someone, not what it reports, so it is no heading.
        let summary = if failure.is_empty() {
            summary
        } else {
            format!("Stopped: {failure}")
        };
        deliveries.push(if result.is_empty() {
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                summary: if summary.is_empty() {
                    format!("{from} is idle")
                } else {
                    format!("{from}: {summary}")
                },
                from,
                sender: String::new(),
                body: String::new(),
            }
        } else {
            ItemContent::Delivery {
                kind: DeliveryKind::Report,
                from,
                sender: String::new(),
                summary,
                body: result.into(),
            }
        });
    }
    deliveries
}

pub(super) const NOTIFICATION_OPEN: &str = "<task-notification>";

/// What the harness answers for an agent that handed its report back as a
/// peer message, which the hand-back already showed.
pub(super) const HANDED_BACK: &str = "This agent's report was delivered to you as a message";

/// What the harness answers for an agent that stopped before reporting.
pub(super) const NOT_REPORTED: &str = "This agent has not reported yet";

/// What the harness answers for an agent that ended without handing a report
/// back, whose last words it withholds.
pub(super) const UNSENT: &str = "The subagent ended without delivering a report";

/// What to show for a harness pointer in place of an agent's result: nothing
/// for a report already shown, and the pointer itself for one never made.
/// `None` when `result` is the report.
pub(super) fn pointer(result: &str) -> Option<&str> {
    if result.starts_with(HANDED_BACK) {
        Some("")
    } else if result.starts_with(NOT_REPORTED) || result.starts_with(UNSENT) {
        Some(result)
    } else {
        None
    }
}

/// Parses the `<task-notification>` elements in `content`: the harness
/// telling the model a background command, monitor or agent finished or
/// produced an event. Text around them is the harness's advice to the model.
pub(super) fn task_notifications(content: &str) -> Vec<ItemContent> {
    notification_elements(content)
        .into_iter()
        .map(task_notification)
        .collect()
}

/// The inner text of each `<task-notification>` element in `content`.
pub(super) fn notification_elements(content: &str) -> Vec<&str> {
    const CLOSE: &str = "</task-notification>";
    let mut elements = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(NOTIFICATION_OPEN) {
        let after = &rest[start + NOTIFICATION_OPEN.len()..];
        // A result or event quotes an agent or a command, either of which may
        // print the closing tag itself; the one the harness wrote is the last
        // before the next element.
        let next = after
            .find(&format!("\n{NOTIFICATION_OPEN}"))
            .unwrap_or(after.len());
        let Some(end) = after[..next].rfind(CLOSE) else {
            break;
        };
        elements.push(&after[..end]);
        rest = &after[next..];
    }
    elements
}

/// What a restored background command says when its session ended before
/// its notification was recorded.
pub(super) const UNRECORDED_BACKGROUND_RESULT: &str =
    "Ran in the background until the session ended. Its result was not recorded.";

/// The calls a notification reports background work they started ended
/// for, each with how it ended. Only a notification that names its call and
/// says how it ended settles one: a Monitor's event names neither.
pub(super) fn notified_calls(content: &str) -> Vec<(String, TaskOutcome)> {
    notified_call_tasks(content)
        .into_iter()
        .map(|(tool, _, outcome)| (tool, outcome))
        .collect()
}

pub(super) fn notified_call_tasks(content: &str) -> Vec<(String, String, TaskOutcome)> {
    notification_heads(content)
        .into_iter()
        .filter_map(|head| {
            let tool = notification_field(head, "tool-use-id").filter(|tool| !tool.is_empty())?;
            let status = task_status(&notification_field(head, "status")?, false)?;
            let summary = notification_field(head, "summary").unwrap_or_default();
            Some((
                tool,
                notification_field(head, "task-id").unwrap_or_default(),
                TaskOutcome::new(status, &summary),
            ))
        })
        .collect()
}

/// The trimmed text of the `name` child of a task notification's `inner` text.
pub(super) fn notification_field(inner: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = inner.find(&open)? + open.len();
    let end = if matches!(name, "result" | "event") {
        inner[start..].rfind(&close)?
    } else {
        inner[start..].find(&close)?
    };
    Some(decode_xml_text(inner[start..start + end].trim()))
}

/// Decode one XML text/attribute boundary. Splitting the original input once
/// prevents a literal `&amp;lt;` from becoming `<`; malformed references survive.
pub(super) fn decode_xml_text(text: &str) -> String {
    let mut parts = text.split('&');
    let mut decoded = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let entity = part.split_once(';').and_then(|(name, rest)| {
            let value = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|number| {
                    let (digits, radix) = number
                        .strip_prefix('x')
                        .or_else(|| number.strip_prefix('X'))
                        .map_or((number, 10), |digits| (digits, 16));
                    (!digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)))
                        .then(|| u32::from_str_radix(digits, radix).ok())
                        .flatten()
                        .and_then(char::from_u32)
                        .filter(|c| *c != '\0')
                }),
            }?;
            Some((value, rest))
        });
        match entity {
            Some((value, rest)) => {
                decoded.push(value);
                decoded.push_str(rest);
            }
            None => {
                decoded.push('&');
                decoded.push_str(part);
            }
        }
    }
    decoded
}

/// The tasks a notification's head names. A resumed session reports all its
/// orphaned agents in one element, with a `<task-id>` for each.
pub(super) fn notification_tasks(head: &str) -> Vec<String> {
    let mut tasks = Vec::new();
    let mut rest = head;
    while let Some(task) = notification_field(rest, "task-id") {
        tasks.push(task);
        let Some((_, after)) = rest.split_once("</task-id>") else {
            break;
        };
        rest = after;
    }
    if tasks.is_empty() {
        tasks.push(String::new());
    }
    tasks
}

/// What a notification says its task is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskNotice {
    /// It has ended, the same as if a system frame had said so.
    Ended(ToolStatus),
    /// It stopped with background work of its own still running, so it is alive
    /// and may report again, though it isn't certain to.
    Waiting,
    /// Another agent took it over; its completion won't be delivered here.
    Elsewhere,
    /// A check-in with no status: it's running.
    Running,
}

impl TaskNotice {
    pub(super) fn report_status(self) -> Option<ToolStatus> {
        match self {
            Self::Ended(status) => Some(status),
            Self::Waiting => Some(ToolStatus::Waiting),
            Self::Elsewhere | Self::Running => None,
        }
    }
}

pub(super) const WAITING_ON_BACKGROUND: &str =
    "Waiting on its own background work; the result so far may be interim";
pub(super) const ENDED_UNREPORTED: &str = "Stopped running without reporting how it went";
pub(super) const STRANDED: &str = "Its background work ended, but it never reported back";
pub(super) const REPORTS_ELSEWHERE: &str = "Continued by another agent, which gets its result";
pub(super) const WAITING_SUMMARY: &str = "is waiting on its own background work";
/// How Claude Code 2.1.296 words the same pause, for an agent that can hand
/// its report back later: its own pointer, in place of any description.
pub(super) const WAITING_POINTER: &str =
    "This agent has not reported yet: it is waiting on its own background work";
pub(super) const INTERIM_NOTE: &str = "may be interim";
pub(super) const ELSEWHERE_SUMMARY: &str = "completion will not be delivered here";

/// Whether a `completed` report is only the agent pausing. Claude Code says so
/// at the end of the summary, after the agent's own description, at the start
/// of the summary when that is its own pointer, or on older versions only in
/// the note beside it.
pub(super) fn interim_notice(status: &str, fields: &Value) -> bool {
    let summary = string(fields, "summary");
    status == "completed"
        && (summary
            .trim_end_matches(['.', ' ', '\n'])
            .ends_with(WAITING_SUMMARY)
            || summary.starts_with(WAITING_POINTER)
            || string(fields, "note").contains(INTERIM_NOTE))
}

/// The same notice's head as the fields `interim_notice` and friends read.
pub(super) fn notice_fields(head: &str) -> Value {
    json!({
        "summary": notification_field(head, "summary").unwrap_or_default(),
        "note": notification_field(head, "note").unwrap_or_default(),
    })
}

/// What the recorded task notifications in `content` say of their tasks, as
/// each one's tool-use ID, task ID and status, `Waiting` for one still going. Claude Code records a
/// background agent finishing only this way: the streamed `task_notification`
/// frame never reaches its transcript.
pub(super) fn notification_outcomes(content: &str) -> Vec<(String, String, ToolStatus)> {
    // The same heads the live notice is read from, so a notice quoted in a
    // result settles nothing here either.
    let mut heads = notification_heads(content);
    // A result quoting a notification can hide the element's end; the first
    // element's identity and status precede its result all the same.
    if heads.is_empty()
        && let Some(start) = content.find(NOTIFICATION_OPEN)
    {
        let inner = &content[start + NOTIFICATION_OPEN.len()..];
        let end = ["<result>", "<event>", "</task-notification>"]
            .into_iter()
            .filter_map(|tag| inner.find(tag))
            .min()
            .unwrap_or(inner.len());
        heads.push(&inner[..end]);
    }
    heads
        .into_iter()
        .flat_map(|head| {
            let tool = notification_field(head, "tool-use-id").unwrap_or_default();
            let status = notification_field(head, "status").unwrap_or_default();
            let fields = notice_fields(head);
            let outcome = if interim_notice(&status, &fields) {
                Some(ToolStatus::Waiting)
            } else if !status.is_empty() {
                task_status(&status, false)
            } else if string(&fields, "summary").contains(ELSEWHERE_SUMMARY) {
                Some(ToolStatus::Stopped)
            } else {
                // A check-in without a status, such as a resume, says the agent
                // was still going, as it does live. History reads it like a
                // pause: the agent was alive at its last word, and ends as one
                // left waiting does unless a later notice settles it.
                Some(ToolStatus::Waiting)
            };
            notification_tasks(head)
                .into_iter()
                .filter_map(move |task| Some((tool.clone(), task, outcome?)))
                .collect::<Vec<_>>()
        })
        .collect()
}

pub(super) fn bounded_failure_detail<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut detail = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() || detail == part {
            continue;
        }
        if !detail.is_empty() {
            detail.push_str("\n\n");
        }
        let remaining = RECORDED_SUMMARY_BYTES.saturating_sub(detail.len());
        detail.push_str(&part[..part.floor_char_boundary(remaining.min(part.len()))]);
        if detail.len() >= RECORDED_SUMMARY_BYTES {
            break;
        }
    }
    if detail.is_empty() {
        "The agent failed without reporting a reason".into()
    } else {
        detail
    }
}

pub(super) fn notification_failure_detail(element: &str) -> String {
    let summary = notification_field(element, "summary").unwrap_or_default();
    let result = notification_field(element, "result").unwrap_or_default();
    bounded_failure_detail([summary.as_str(), result.as_str()])
}

pub(super) fn task_notice(head: &str) -> Option<TaskNotice> {
    let status = notification_field(head, "status").unwrap_or_default();
    let fields = notice_fields(head);
    if interim_notice(&status, &fields) {
        Some(TaskNotice::Waiting)
    } else if let Some(ended) = task_status(&status, false) {
        Some(TaskNotice::Ended(ended))
    } else if !status.is_empty() {
        None
    } else if string(&fields, "summary").contains(ELSEWHERE_SUMMARY) {
        Some(TaskNotice::Elsewhere)
    } else {
        Some(TaskNotice::Running)
    }
}

/// What the tasks in a live notification are doing, as tool-use ID, task ID and
/// notice. Only the head of the element says so: Claude Code also sends
/// statusless check-ins for work that is still running, and a Monitor's
/// `<event>` may carry text of its own.
pub(super) fn live_notifications(content: &str) -> Vec<(String, String, TaskNotice)> {
    let mut outcomes = Vec::new();
    for head in notification_heads(content) {
        let Some(notice) = task_notice(head) else {
            continue;
        };
        let tool = notification_field(head, "tool-use-id").unwrap_or_default();
        for task in notification_tasks(head) {
            outcomes.push((tool.clone(), task, notice));
        }
    }
    outcomes
}

/// The head of each `<task-notification>` element in `content`: what precedes
/// its result or event. A result is opaque and may quote a notification, so
/// an element counts only once its result has closed and the harness's close
/// follows; a truncated report says nothing.
pub(super) fn notification_heads(content: &str) -> Vec<&str> {
    // Well beyond any real report, which current versions escape anyway. Each
    // candidate end rescans what follows it, on the provider's reader thread.
    const MAX_RESULT_ENDS: usize = 64;
    const CLOSE: &str = "</task-notification>";
    const RESULT_OPEN: &str = "<result>";
    const RESULT_END: &str = "</result>";
    // The length of a run of complete harness elements such as `<usage>` and
    // `<worktree>` through the close that follows them. Prose or a nested
    // notification means this wasn't the end of the element.
    let closed = |tail: &str| -> Option<usize> {
        // Harness elements never hold a close, so nothing past the first one
        // needs reading.
        let tail = &tail[..tail.find(CLOSE)? + CLOSE.len()];
        let mut at = tail;
        loop {
            at = at.trim_start();
            if let Some(after) = at.strip_prefix(CLOSE) {
                return Some(tail.len() - after.len());
            }
            let (name, _) = at.strip_prefix('<')?.split_once('>')?;
            if name.is_empty()
                || name == "task-notification"
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                return None;
            }
            at = at.split_once(&format!("</{name}>"))?.1;
        }
    };
    let mut heads = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(NOTIFICATION_OPEN) {
        let inner = &rest[start + NOTIFICATION_OPEN.len()..];
        // The head ends before the first close, so the other tags are only
        // looked for up to there rather than through every later element.
        let close = inner.find(CLOSE).unwrap_or(inner.len());
        let head_end = [RESULT_OPEN, "<event>"]
            .into_iter()
            .filter_map(|tag| inner[..close].find(tag))
            .min()
            .unwrap_or(close);
        let head = &inner[..head_end];
        let body = &inner[head_end..];
        let next = if body.starts_with(RESULT_OPEN) {
            // Prefer the end that balances the result's tags and that another
            // element follows; otherwise any end a close follows.
            let (mut balanced, mut boundary, mut last) = (None, None, None);
            let (mut opens, mut ends, mut counted) = (0, 0, 0);
            let candidates = body
                .match_indices(RESULT_END)
                .map(|(at, _)| at)
                .take(MAX_RESULT_ENDS)
                // Only when no nearer end closed the element.
                .chain(std::iter::once_with(|| body.rfind(RESULT_END)).flatten());
            for at in candidates {
                if at < counted {
                    continue;
                }
                opens += body[counted..at].matches(RESULT_OPEN).count();
                ends += 1;
                counted = at + RESULT_END.len();
                let tail = &body[counted..];
                let Some(end) = closed(tail) else {
                    continue;
                };
                let after = &tail[end..];
                last = Some(after);
                if opens == ends {
                    balanced = Some(after);
                    if after.trim_start().starts_with(NOTIFICATION_OPEN) {
                        boundary = balanced;
                        break;
                    }
                }
            }
            boundary.or(balanced).or(last)
        } else if let Some(rest) = body.strip_prefix(CLOSE) {
            Some(rest)
        } else if body.starts_with("<event>") {
            body.split_once("</event>")
                .and_then(|(_, tail)| closed(tail).map(|end| &tail[end..]))
        } else {
            None
        };
        let Some(next) = next else {
            return heads;
        };
        heads.push(head);
        if !next.trim_start().starts_with(NOTIFICATION_OPEN) {
            break;
        }
        rest = next;
    }
    heads
}

/// A background agent's status change, with nothing else about it changing.
pub(super) fn subagent_status(
    id: String,
    status: ToolStatus,
    detail: Option<&str>,
    background: bool,
) -> Event {
    Event::Subagent {
        model: None,
        waiting: None,
        detail: detail.map(str::to_owned),
        id,
        kind: String::new(),
        description: String::new(),
        status: Some(status),
        background: background.then_some(true),
    }
}

/// What a Claude task status says of the task, or `None` while it runs. A
/// notification is sent when a task stops, so one without a status reports
/// that it finished.
pub(super) fn task_status(status: &str, notification: bool) -> Option<ToolStatus> {
    match status {
        "completed" => Some(ToolStatus::Succeeded),
        "failed" => Some(ToolStatus::Failed),
        "killed" | "stopped" | "cancelled" | "canceled" => Some(ToolStatus::Stopped),
        _ if notification => Some(ToolStatus::Succeeded),
        _ => None,
    }
}

/// The agent ID Claude Code gave the agent an `Agent` call started, which
/// `SendMessage` and `TaskStop` name it by: the structured result's, or the
/// `agentId: ` line its text carries for the model.
pub(super) fn agent_address(structured: &Value, output: &str) -> Option<String> {
    structured["agentId"]
        .as_str()
        .or_else(|| {
            output
                .lines()
                .find_map(|line| line.strip_prefix("agentId: "))
                .and_then(|rest| rest.split_whitespace().next())
        })
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
}

/// What Claude Code reports about a tool's result beside its text:
/// `tool_use_result` on the wire and `toolUseResult` in a transcript.
pub(super) fn structured_result(frame: &Value) -> &Value {
    match &frame["tool_use_result"] {
        Value::Null => &frame["toolUseResult"],
        result => result,
    }
}

/// Whether a user frame carrying a single tool result acknowledges an agent
/// Claude Code runs in the background, which it may do unasked. The structured
/// result is `tool_use_result` on the wire and `toolUseResult` in a transcript.
pub(super) fn async_launch(frame: &Value) -> bool {
    frame["message"]["content"]
        .as_array()
        .is_some_and(|blocks| {
            blocks
                .iter()
                .filter(|block| string(block, "type") == "tool_result")
                .count()
                == 1
        })
        && ["tool_use_result", "toolUseResult"]
            .into_iter()
            .any(|key| string(&frame[key], "status") == "async_launched")
}

pub(super) fn peer_delivery(origin: &Value, content: Option<&str>) -> Option<ItemContent> {
    let mut peer = content.and_then(peer_envelope).unwrap_or_default();
    if let Some(body) = origin["body"]
        .as_str()
        .filter(|body| !body.trim().is_empty())
    {
        peer.body = body.into();
    }
    if let Some(name) = origin["name"].as_str().filter(|name| !name.is_empty()) {
        peer.from = name.into();
    }
    if let Some(id) = origin["senderTaskId"].as_str().filter(|id| !id.is_empty()) {
        peer.sender = id.into();
    }
    if peer.from.is_empty() {
        peer.from = string(origin, "from").into();
    }
    let delivery = peer.finish(origin["handback"].as_bool() == Some(true));
    match &delivery {
        ItemContent::Delivery { body, .. } if !body.is_empty() => Some(delivery),
        _ => None,
    }
}

/// The queue entry UUID on a `queued_command` attachment carrying a peer
/// delivery, if present. Used to avoid duplicating a delivery that also has a
/// matching `user` frame.
pub(super) fn queued_peer_source(record: &Value) -> Option<&str> {
    let attachment = &record["attachment"];
    (string(attachment, "type") == "queued_command"
        && string(attachment, "commandMode") != "task-notification"
        && string(&attachment["origin"], "kind") == "peer")
        .then(|| attachment["source_uuid"].as_str())
        .flatten()
        .filter(|id| !id.is_empty())
}

fn queued_peer_prompt(record: &Value) -> Option<String> {
    if string(record, "type") != "attachment" {
        return None;
    }
    let attachment = &record["attachment"];
    if string(attachment, "type") != "queued_command"
        || string(attachment, "commandMode") == "task-notification"
    {
        return None;
    }
    let origin = &attachment["origin"];
    if string(origin, "kind") != "peer" {
        return None;
    }
    let prompt = message_text(&attachment["prompt"]);
    peer_delivery(origin, prompt.as_deref())?;
    Some(prompt.unwrap_or_default())
}

/// Whether `record` is a `queued_command` attachment carrying a peer message
/// or subagent hand-back that [`peer_delivery`] can display.
pub(super) fn has_queued_peer_delivery(record: &Value) -> bool {
    queued_peer_prompt(record).is_some()
}

/// Rewrites a `queued_command` attachment carrying a peer message or subagent
/// hand-back into the user-role frame it reached the model as, keeping
/// `origin` intact so `delivery()` -> `Peer::finish` produces the Report or
/// Message.
pub(super) fn promote_queued_peer_attachment(frame: &mut Value) -> bool {
    let Some(prompt) = queued_peer_prompt(frame) else {
        return false;
    };
    let origin = frame["attachment"]["origin"].clone();
    frame["type"] = json!("user");
    frame["isMeta"] = Value::Null;
    frame["origin"] = origin;
    frame["message"] = json!({"role": "user", "content": prompt});
    true
}

/// Whether `record` is a `queued_command` attachment holding a message the
/// reader sent while a turn was under way. Claude Code records one it takes
/// into the running turn only this way, never as a `user` record.
pub(super) fn has_queued_reader_message(record: &Value) -> bool {
    let attachment = &record["attachment"];
    string(record, "type") == "attachment"
        && string(attachment, "type") == "queued_command"
        && string(attachment, "commandMode") == "prompt"
        && string(&attachment["origin"], "kind") == "human"
        && attachment["isMeta"] != true
        && match &attachment["prompt"] {
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(blocks) => !blocks.is_empty(),
            _ => false,
        }
}

/// The UUID the reader's queued message was sent with, which names it live;
/// its attachment has another.
pub(super) fn queued_reader_source(record: &Value) -> Option<&str> {
    has_queued_reader_message(record)
        .then(|| record["attachment"]["source_uuid"].as_str())
        .flatten()
        .filter(|id| !id.is_empty())
}

/// Rewrites a `queued_command` attachment holding the reader's message into
/// the `user` frame it was sent as, under the UUID it was sent with, so that
/// it is the same item live and reopened.
fn promote_queued_reader_message(frame: &mut Value) -> bool {
    if !has_queued_reader_message(frame) {
        return false;
    }
    if let Some(source) = queued_reader_source(frame).map(str::to_owned) {
        frame["uuid"] = json!(source);
    }
    let attachment = frame["attachment"].take();
    frame["type"] = json!("user");
    frame["isMeta"] = Value::Null;
    frame["origin"] = attachment["origin"].clone();
    frame["message"] = json!({"role": "user", "content": attachment["prompt"]});
    true
}

/// Rewrites a `queued_command` attachment carrying a task notification, a peer
/// delivery or the reader's message into the user-role frame it reached the
/// model as.
pub(super) fn promote_queued_attachment(frame: &mut Value) -> bool {
    if string(frame, "type") != "attachment" {
        return false;
    }
    if let Some(prompt) = recorded_notification(frame) {
        frame["type"] = json!("user");
        frame["isMeta"] = Value::Null;
        frame["origin"] = json!({"kind": "task-notification"});
        frame["message"] = json!({"role": "user", "content": prompt});
        return true;
    }
    promote_queued_peer_attachment(frame) || promote_queued_reader_message(frame)
}

/// The task notification text a transcript record holds, if any. Claude Code
/// records one as the queued command that delivered it to the model, as the
/// queue operation that held it until then, or, in older transcripts, as a
/// user frame.
pub(super) fn recorded_notification(record: &Value) -> Option<String> {
    let enveloped = |text: String| {
        text.trim_start()
            .starts_with(NOTIFICATION_OPEN)
            .then_some(text)
    };
    match string(record, "type") {
        "attachment" => {
            let attachment = &record["attachment"];
            let notification = string(attachment, "commandMode") == "task-notification"
                || string(&attachment["origin"], "kind") == "task-notification";
            (string(attachment, "type") == "queued_command" && notification)
                .then(|| message_text(&attachment["prompt"]))
                .flatten()
        }
        "queue-operation" if string(record, "operation") == "enqueue" => record["content"]
            .as_str()
            .filter(|text| text.trim_start().starts_with(NOTIFICATION_OPEN))
            .map(str::to_owned),
        "user" => {
            let content = message_text(&record["message"]["content"]);
            match string(&record["origin"], "kind") {
                "task-notification" => content,
                "" => content.and_then(enveloped),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn task_notification(inner: &str) -> ItemContent {
    let element = |name: &str| notification_field(inner, name);
    let mut summary = element("summary")
        .filter(|summary| !summary.trim().is_empty())
        .unwrap_or_else(|| background_task_heading(&element("status").unwrap_or_default(), ""));
    // A finished agent's result is its report: headless Claude Code hands a
    // background agent's final message back this way rather than as a peer's.
    let (kind, mut body) = match element("result") {
        Some(result) => match pointer(&result) {
            Some(shown) => (DeliveryKind::Notice, shown.to_owned()),
            None => (DeliveryKind::Report, result),
        },
        None => (DeliveryKind::Notice, element("event").unwrap_or_default()),
    };
    if kind == DeliveryKind::Notice
        && let Some((heading, command)) = command_notification(
            &summary,
            &element("status").unwrap_or_default(),
            "",
            "",
            false,
        )
    {
        summary = heading;
        body = command;
    }
    ItemContent::Delivery {
        kind,
        from: String::new(),
        sender: element("task-id").unwrap_or_default(),
        summary,
        body,
    }
}

/// A background completion's prose is a status, not a useful title or output.
/// Keep its command available once as literal detail and use only the original
/// Bash description as a human title. A lifecycle task's description can be the
/// raw shell command, so it is not sufficient provenance for a title.
pub(super) fn command_notification(
    summary: &str,
    status: &str,
    description: &str,
    command: &str,
    known_command: bool,
) -> Option<(String, String)> {
    let rest = summary.strip_prefix("Background command ");
    if rest.is_none() && !known_command {
        return None;
    }
    let exit = summary_exit_code(summary);
    let outcome_text = background_command_outcome(summary);
    let failed = exit.is_some_and(|exit| exit != 0)
        || matches!(status, "failed" | "error")
        || outcome_text.is_some_and(|outcome| {
            outcome == "failed" || outcome.starts_with("failed with exit code ")
        });
    let outcome = if failed {
        exit.map_or_else(|| "failed".into(), |exit| format!("failed (exit {exit})"))
    } else if matches!(status, "stopped" | "killed")
        || outcome_text.is_some_and(|outcome| outcome.starts_with("was "))
    {
        "stopped".into()
    } else {
        "finished".into()
    };
    let heading = if description.trim().is_empty()
        || description.trim() == command.trim()
        || description.contains('\n')
    {
        format!("Background command {outcome}")
    } else {
        format!("{} · {outcome}", description.trim())
    };
    let detail = if command.trim().is_empty() {
        rest.zip(outcome_text)
            .and_then(|(text, outcome)| text.strip_suffix(outcome))
            .and_then(|subject| subject.trim_end().strip_prefix('"')?.strip_suffix('"'))
            .unwrap_or_default()
            .to_owned()
    } else {
        command.to_owned()
    };
    Some((heading, detail))
}

/// Use the same fallback when either transport omits an informative summary.
pub(super) fn background_task_heading(status: &str, description: &str) -> String {
    let status = if status.trim().is_empty() {
        "updated"
    } else {
        status.trim()
    };
    if description.is_empty() {
        format!("Background task {status}")
    } else {
        format!("Background task \"{description}\" {status}")
    }
}

/// A streamed `task_notification` frame as the delivery its recorded turn
/// reads as. The frame carries an agent's result, or a command's account of
/// itself, as its `summary`; the agent's name is the description its task
/// started with.
pub(super) fn live_notification(
    frame: &Value,
    description: &str,
    kind: Option<ReportTask>,
) -> ItemContent {
    let summary = string(frame, "summary").trim();
    let status = string(frame, "status");
    let task = string(frame, "task_id").to_owned();
    let Some(task_kind) = kind else {
        // Stream-json fields are JSON strings, not XML text. Their literal
        // entities must survive; only the recorded wrapper is decoded.
        let command = command_notification(summary, status, "", "", false);
        return ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: task,
            summary: command
                .as_ref()
                .map(|(heading, _)| heading.clone())
                .unwrap_or_else(|| {
                    if summary.is_empty() {
                        background_task_heading(status, description)
                    } else {
                        summary.into()
                    }
                }),
            body: command
                .map(|(_, detail)| detail)
                .unwrap_or_else(|| string(frame, "event").to_owned()),
        };
    };
    let origin = match task_kind {
        ReportTask::Agent => "Agent",
        ReportTask::Workflow => "Workflow",
    };
    let subject = if description.is_empty() {
        origin.to_owned()
    } else {
        format!("{origin} \"{description}\"")
    };
    let outcome = match status {
        "failed" => "failed",
        "stopped" | "killed" => "was stopped",
        _ => "finished",
    };
    let heading = format!("{subject} {outcome}");
    let (kind, body) = match pointer(summary) {
        _ if summary.is_empty() => (DeliveryKind::Notice, ""),
        Some(shown) => (DeliveryKind::Notice, shown),
        None => (DeliveryKind::Report, summary),
    };
    ItemContent::Delivery {
        kind,
        from: String::new(),
        sender: task,
        summary: heading,
        body: body.into(),
    }
}
