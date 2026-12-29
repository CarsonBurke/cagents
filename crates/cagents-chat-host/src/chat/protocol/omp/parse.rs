use super::*;

pub(super) fn slash_name(prompt: &str) -> Option<&str> {
    // OMP splits command arguments at the first literal space.
    let command = prompt.strip_prefix('/')?;
    let name = command.split_once(' ').map_or(command, |(name, _)| name);
    // OMP matches that whole word against command names, so a prompt that
    // starts with a path such as `/tmp/log.txt` reaches the model as written.
    // MCP prompt commands are named `server:prompt` and may contain a slash.
    (!name.contains('/') || name.contains(':')).then_some(name)
}

pub(super) fn has_diagnostic(reason: &str) -> bool {
    !reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)]
        .trim()
        .is_empty()
}

/// The answer to whoever wrote a message OMP didn't take, which gives them
/// the message back.
pub(super) fn refused_prompt(request: &str, reason: &str) -> PromptAcknowledgement {
    let message = crate::chat::failure::OMP_PROMPT_REFUSED;
    let reason = reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)].trim();
    PromptAcknowledgement::Settled {
        request: request.into(),
        result: Err(if reason.is_empty() {
            message.into()
        } else {
            format!("{message} {reason}")
        }),
    }
}

/// Which of the reader's messages in `handed` each of `entries` is, which the
/// Stop `stop` took back from one queue. OMP held those `held` before the Stop,
/// and `cut` entries are missing at the end.
pub(super) fn match_returned(
    entries: &[Value],
    handed: &VecDeque<Handed>,
    held: &[usize],
    cut: bool,
    stop: u64,
) -> Vec<Option<usize>> {
    // OMP reads them in order, so it returns the last ones it held, though
    // perhaps in words of its own.
    if !cut
        && handed.iter().all(|message| message.stop.is_none())
        && let Some(read) = held.len().checked_sub(entries.len())
        && held[read..].iter().zip(entries).all(|(at, entry)| {
            handed[*at].may_be_rewritten() || handed[*at].says(text(entry, "text"))
        })
    {
        return held[read..].iter().copied().map(Some).collect();
    }
    let mut matched = Vec::with_capacity(entries.len());
    for entry in entries {
        let said = text(entry, "text");
        let free = |at: &usize| !matched.contains(&Some(*at)) && handed[*at].says(said);
        let at = held.iter().copied().find(free).or_else(|| {
            (0..handed.len())
                // The Stop it names may be a later one, sent before this
                // one's answer.
                .filter(|at| handed[*at].stop.is_some() && handed[*at].sequence < stop)
                .find(free)
        });
        matched.push(at);
    }
    matched
}

pub(super) fn prompt_failure_notice(reason: &str, refused: bool) -> Item {
    const REASON_PREVIEW_BYTES: usize = 160;
    let heading = if refused {
        "Your prompt was not sent."
    } else {
        "Oh My Pi reported a prompt failure."
    };
    let reason = reason.trim();
    let (first, rest) = reason
        .split_once(['\r', '\n'])
        .map_or((reason, ""), |(first, rest)| (first, rest.trim_start()));
    let (summary, body) = if first.len() > REASON_PREVIEW_BYTES {
        let preview = &first[..first.floor_char_boundary(REASON_PREVIEW_BYTES)];
        (format!("{heading} {preview}…"), reason)
    } else if first.is_empty() {
        (heading.into(), rest)
    } else {
        (format!("{heading} {first}"), rest)
    };
    Item {
        id: format!("omp-prompt-refusal:{}", uuid::Uuid::new_v4()),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary,
            body: body.into(),
        },
        started_at: None,
        at: None,
    }
}

pub(super) fn prompt_failure_reason<'a>(
    receipt_reason: Option<&'a str>,
    assistant_reason: Option<&'a str>,
) -> &'a str {
    receipt_reason
        .filter(|reason| has_diagnostic(reason))
        .or(assistant_reason)
        .unwrap_or("Oh My Pi did not report why the prompt failed.")
}

/// `reason` for a prompt whose conversation the pane has since left. The notice
/// carries the pane's name and opens it, so it says the failure isn't that of
/// the chat now there, and which it was where `chat` names it.
pub(super) fn earlier_chat_failure(chat: Option<&str>, reason: &str) -> String {
    match chat {
        Some(chat) => {
            let chat = crate::notifications::presentation::title(chat);
            format!("“{chat}”, an earlier chat in this pane, failed: {reason}")
        }
        None => format!("An earlier chat in this pane failed: {reason}"),
    }
}

pub(super) fn publish_detached_failure(request: &str, reason: &str, step: &mut Step) {
    step.suppress_current_notification = true;
    step.detached_turn_content = Some(crate::notifications::Content {
        preview: crate::notifications::presentation::preview(reason),
        ..Default::default()
    });
    TurnBoundary::Finished {
        key: Some(format!("omp-request:{request}")),
        outcome: crate::notifications::Kind::Failed,
    }
    .publish(&mut step.events);
}

pub(super) fn run_boundary_usage(before: &chat::Usage, messages: &Value) -> Option<chat::Usage> {
    let mut usage = before.clone();
    let mut observed = false;
    for message in messages
        .as_array()?
        .iter()
        .filter(|message| message["role"] == "assistant")
    {
        let input = message["usage"]["input"].as_u64()?;
        let output = message["usage"]["output"].as_u64()?;
        observed = true;
        usage.input_tokens = usage.input_tokens.saturating_add(input);
        usage.output_tokens = usage.output_tokens.saturating_add(output);
        usage.cost_microusd = usage.cost_microusd.and_then(|before| {
            let cost = message["usage"]["cost"]["total"].as_f64()?;
            (cost.is_finite() && cost >= 0.0)
                .then(|| before.saturating_add((cost * 1_000_000.0) as u64))
        });
    }
    observed.then_some(usage)
}

pub(super) fn valid_child_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256
}

pub(super) fn child_progress(payload: &Value) -> &Value {
    payload
        .get("progress")
        .filter(|progress| progress.is_object())
        .unwrap_or(payload)
}

pub(super) fn optional_child_history(
    prefix: &[u8],
    pending: &HashMap<String, String>,
) -> Option<String> {
    // OMP writes the response header before its data. Only that exact
    // envelope can authorize omitting a body from the child transcript.
    let key = b"\"data\":";
    let end = prefix.windows(key.len()).position(|bytes| bytes == key)? + key.len();
    let mut envelope = prefix[..end].to_vec();
    envelope.extend_from_slice(b"null}");
    let envelope: Value = serde_json::from_slice(&envelope).ok()?;
    let id = envelope["id"].as_str()?;
    (envelope["type"] == "response"
        && envelope["command"] == "get_subagent_messages"
        && envelope["success"] == true
        && pending.contains_key(id))
    .then(|| id.to_owned())
}

pub(super) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
/// The conversation's own name, or `None` when OMP labelled the session with
/// something else.
///
/// The surface draws this as the chat's heading, and `sessionName` carries
/// whatever last labelled the session. A harness that routes a stream of
/// events through a session labels it with the kind of the event - `irc`,
/// `system_notice` - and the reader then reads an internal event kind as the
/// name of their own conversation. A heading is the conversation's title or
/// nothing, so the label is refused here, where it enters the model, rather
/// than being dressed up in the view.
///
/// The refusal is by shape rather than by a list of known kinds, because a
/// harness is free to invent one: a title is written for a person and reads
/// as prose, while an event kind, a channel and a notice category are single
/// lower-case slugs.
pub(super) fn session_title(value: &Value) -> Option<String> {
    let name = value.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let slug = name.chars().all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '_' | '-' | '.' | '/' | ':' | '#')
    });
    (!slug).then(|| name.to_owned())
}
pub(super) fn agent_continues(frame: &Value) -> bool {
    frame["isTerminal"].as_bool() == Some(false) || frame["willContinue"].as_bool() == Some(true)
}

pub(super) fn is_exchange_message(message: &Value) -> bool {
    matches!(text(message, "role"), "assistant" | "user")
}

#[derive(Default)]
pub(super) struct ChildBuffer {
    pub(super) frames: Vec<ChildFrame>,
    content_frames: usize,
    bytes: usize,
}

impl ChildBuffer {
    pub(super) fn push(&mut self, frame: ChildFrame) -> Result<(), ChildFrame> {
        const FRAME_LIMIT: usize = 128;
        match &frame {
            ChildFrame::Content(event) => {
                let bytes = event.to_string().len();
                if self.content_frames == FRAME_LIMIT || self.bytes + bytes > 512 * 1024 {
                    return Err(frame);
                }
                self.content_frames += 1;
                self.bytes += bytes;
            }
            ChildFrame::Status(status) => {
                // Progress and lifecycle can repeat the same settlement.
                if matches!(self.frames.last(), Some(ChildFrame::Status(last)) if last == status) {
                    return Ok(());
                }
                // Status changes stay in stream order, with their own bound.
                if self.frames.len() - self.content_frames == FRAME_LIMIT {
                    return Err(frame);
                }
            }
        }
        self.frames.push(frame);
        Ok(())
    }
}

pub(super) enum ChildFrame {
    Content(Value),
    Status(ToolStatus),
}

// A child can finish messages while its disk snapshot is in flight. Match
// buffered message lifecycles backwards to the saved occurrences so their
// partials cannot add rows or replace the completed snapshot.
pub(super) fn child_history_overlaps(
    messages: &[Value],
    frames: &[ChildFrame],
) -> Vec<Option<usize>> {
    let mut matches = vec![None; frames.len()];
    if messages.is_empty() {
        return matches;
    }
    let mut active = HashMap::new();
    let mut before = messages.len();
    for (index, (frame, found)) in frames.iter().zip(&mut matches).enumerate().rev() {
        let ChildFrame::Content(frame) = frame else {
            continue;
        };
        let kind = text(frame, "type");
        if kind == "agent_end" {
            if let Some(message) = child_exchange(frame) {
                // The summary can repeat a completion earlier in the buffer.
                // Match it without consuming another saved occurrence.
                *found = messages[..before]
                    .iter()
                    .rposition(|saved| child_history_message_matches(saved, message));
            }
            continue;
        }
        if !matches!(kind, "message_start" | "message_update" | "message_end") {
            continue;
        }
        let message = stream_message(frame);
        let role = text(message, "role");
        if role.is_empty() || role == "toolResult" {
            continue;
        }
        if kind == "message_end" {
            active.remove(role);
        }
        let matched = active.entry(role).or_insert_with(|| {
            if kind == "message_end" {
                return messages[..before]
                    .iter()
                    .rposition(|saved| child_history_message_matches(saved, message));
            }
            if kind == "message_update" && !buffered_message_started(&frames[..index], role) {
                return messages[..before]
                    .iter()
                    .rposition(|saved| child_history_content_matches(saved, message));
            }
            None
        });
        *found = *matched;
        if matches!(kind, "message_start" | "message_end")
            && let Some(index) = *matched
        {
            before = before.min(index);
        }
        if kind == "message_start" {
            active.remove(role);
        }
    }
    matches
}

pub(super) fn child_history_message_matches(saved: &Value, live: &Value) -> bool {
    child_history_content_matches(saved, live)
        && saved["stopReason"] == live["stopReason"]
        && saved["errorMessage"] == live["errorMessage"]
        && compatible_response_ids(text(saved, "responseId"), text(live, "responseId"))
        && !matches!((saved["completedAt"].as_u64(), live["completedAt"].as_u64()),
            (Some(saved), Some(live)) if saved != live)
}

pub(super) fn child_history_content_matches(saved: &Value, live: &Value) -> bool {
    text(saved, "role") == text(live, "role")
        && saved["timestamp"] == live["timestamp"]
        && live.get("content").is_some()
        && saved["content"] == live["content"]
}

pub(super) fn compatible_response_ids(first: &str, second: &str) -> bool {
    first.is_empty() || second.is_empty() || first == second
}

pub(super) fn buffered_message_started(frames: &[ChildFrame], role: &str) -> bool {
    frames
        .iter()
        .rev()
        .filter_map(|frame| match frame {
            ChildFrame::Content(frame) => Some(frame),
            ChildFrame::Status(_) => None,
        })
        .map(|frame| (text(frame, "type"), text(&frame["message"], "role")))
        .find(|(kind, frame_role)| {
            matches!(*kind, "message_start" | "message_end") && *frame_role == role
        })
        .is_some_and(|(kind, _)| kind == "message_start")
}

// An OMP worker can write its reply before the RPC thread receives the end
// event. Completed frames have first claim on saved occurrences. A trailing
// stream can tentatively reuse a later saved row until we see its actual end.
pub(super) fn trailing_child_overlaps(
    messages: &[Value],
    frames: &[ChildFrame],
    overlaps: &mut [Option<usize>],
) -> Vec<usize> {
    let mut start = frames.len();
    let mut partial = None;
    for (index, frame) in frames.iter().enumerate().rev() {
        let ChildFrame::Content(frame) = frame else {
            continue;
        };
        let kind = text(frame, "type");
        if matches!(kind, "agent_start" | "agent_end") {
            break;
        }
        let message = stream_message(frame);
        if text(message, "role") != "assistant" {
            continue;
        }
        match kind {
            "message_start" | "message_update" => {
                start = index;
                if message.get("content").is_some() {
                    partial.get_or_insert(message);
                }
                if kind == "message_start" {
                    break;
                }
            }
            "message_end" => break,
            _ => {}
        }
    }
    let Some(partial) = partial.filter(|message| match &message["content"] {
        Value::String(text) => !text.is_empty(),
        Value::Array(blocks) => !blocks.is_empty(),
        _ => false,
    }) else {
        return Vec::new();
    };
    let after = overlaps[..start]
        .iter()
        .flatten()
        .max()
        .map_or(0, |index| index + 1);
    let candidates: Vec<_> = messages
        .iter()
        .enumerate()
        .skip(after)
        .filter_map(|(index, saved)| child_history_prefix_matches(saved, partial).then_some(index))
        .collect();
    if let Some(&saved) = candidates.first() {
        // These frames only need to know a saved row already owns their prefix.
        // Leave the exact choice to the later completion.
        for (frame, overlap) in frames[start..].iter().zip(&mut overlaps[start..]) {
            if matches!(frame, ChildFrame::Content(frame) if
                matches!(text(frame, "type"), "message_start" | "message_update")
                && text(stream_message(frame), "role") == "assistant")
            {
                *overlap = Some(saved);
            }
        }
    }
    candidates
}

pub(super) fn child_history_prefix_matches(saved: &Value, partial: &Value) -> bool {
    if text(saved, "role") != text(partial, "role")
        || saved["timestamp"].as_u64().is_none()
        || saved["timestamp"] != partial["timestamp"]
        || !compatible_response_ids(text(saved, "responseId"), text(partial, "responseId"))
    {
        return false;
    }
    if let (Some(saved), Some(partial)) = (saved["content"].as_str(), partial["content"].as_str()) {
        return saved.starts_with(partial);
    }
    let (Some(saved), Some(partial)) = (saved["content"].as_array(), partial["content"].as_array())
    else {
        return false;
    };
    saved.len() >= partial.len()
        && saved
            .iter()
            .zip(partial)
            .enumerate()
            .all(|(index, (saved, partial_block))| {
                let kind = text(partial_block, "type");
                match kind {
                    "text" | "thinking" if text(saved, "type") == kind => {
                        match (saved[kind].as_str(), partial_block[kind].as_str()) {
                            (Some(saved), Some(prefix)) if index + 1 == partial.len() => {
                                saved.starts_with(prefix)
                            }
                            (saved, partial) => saved == partial,
                        }
                    }
                    _ => saved == partial_block,
                }
            })
}

pub(super) struct PendingChildOverlap {
    pub(super) key: String,
    pub(super) message: Value,
    pub(super) older_than_history: bool,
}

#[derive(Default)]
pub(super) struct Child {
    adapter: Omp,
    pub(super) pending_overlaps: Vec<PendingChildOverlap>,
    // A terminal summary can follow a late end for a run that the journal
    // already shows was superseded.
    superseded_end: Option<ExchangeIdentity>,
    pub(super) pending_error: Option<AssistantError>,
    // A terminal summary can repeat the last message after we reported its
    // error. Keep its identity without keeping the diagnostic body around.
    last_exchange: Option<ExchangeIdentity>,
}

pub(super) struct ExchangeIdentity {
    role: Role,
    timestamp: Option<u64>,
    completed_at: Option<u64>,
    failed: bool,
    response_id: String,
}

impl ExchangeIdentity {
    fn new(message: &Value) -> Self {
        Self {
            role: if text(message, "role") == "user" {
                Role::User
            } else {
                Role::Assistant
            },
            timestamp: message["timestamp"].as_u64(),
            completed_at: message["completedAt"].as_u64(),
            failed: assistant_error_reason(message).is_some(),
            response_id: text(message, "responseId").into(),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.role == other.role
            && self.timestamp == other.timestamp
            && !matches!((self.completed_at, other.completed_at), (Some(a), Some(b)) if a != b)
            && self.failed == other.failed
            && compatible_response_ids(&self.response_id, &other.response_id)
    }
}

impl Child {
    pub(super) fn receive(
        &mut self,
        id: &str,
        frame: Value,
        saved_key: Option<&str>,
        older_than_history: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let partial = &frame["assistantMessageEvent"]["partial"];
        let kind = text(&frame, "type");
        // A candidate belongs to the open assistant message alone. If its
        // stream diverges, let the next authoritative partial render normally.
        let mut completed_overlap = None;
        if matches!(kind, "agent_start" | "agent_end") {
            self.pending_overlaps.clear();
        } else if !self.pending_overlaps.is_empty()
            && saved_key.is_none()
            && text(stream_message(&frame), "role") == "assistant"
        {
            match kind {
                "message_update" => {
                    self.pending_overlaps.retain(|overlap| {
                        child_history_prefix_matches(&overlap.message, stream_message(&frame))
                    });
                    if !self.pending_overlaps.is_empty() {
                        return Ok(());
                    }
                }
                "message_start" => self.pending_overlaps.clear(),
                "message_end" => {
                    completed_overlap = self.pending_overlaps.drain(..).find(|overlap| {
                        child_history_message_matches(&overlap.message, &frame["message"])
                    });
                }
                _ => {}
            }
        }
        let saved_key = saved_key.or(completed_overlap
            .as_ref()
            .map(|overlap| overlap.key.as_str()));
        let late_superseded = completed_overlap
            .as_ref()
            .is_some_and(|overlap| overlap.older_than_history);
        let older_than_history = older_than_history || late_superseded;
        let message = match kind {
            "message_end" => &frame["message"],
            // Replace the item with the authoritative partial. The snapshot
            // may already include the delta this frame describes.
            "message_update" if partial.is_object() => partial,
            // The child transcript uses these boundaries to settle errors.
            // Parent turn status and refresh requests have no child equivalent.
            "agent_end" => {
                let superseded = self
                    .superseded_end
                    .take()
                    .zip(child_exchange(&frame))
                    .is_some_and(|(end, summary)| end.matches(&ExchangeIdentity::new(summary)));
                if !older_than_history && !superseded && !agent_continues(&frame) {
                    if let Some(message) = child_exchange(&frame) {
                        let exchange = ExchangeIdentity::new(message);
                        let active = self.adapter.messages.close(message, saved_key);
                        if active.is_some()
                            || !self
                                .last_exchange
                                .as_ref()
                                .is_some_and(|last| last.matches(&exchange))
                        {
                            // A summary only publishes a row when it supplies
                            // a failure notice. Reuse a saved or active key.
                            self.pending_error =
                                assistant_error_reason(message).map(|reason| AssistantError {
                                    key: saved_key.map(str::to_owned).or(active).unwrap_or_else(
                                        || self.adapter.messages.live("message_end", message),
                                    ),
                                    reason: reason.into(),
                                    at: saved_key.and(message_time(message)),
                                });
                            self.last_exchange = Some(exchange);
                        }
                    }
                    self.report_error(id, step);
                }
                return Ok(());
            }
            "agent_start" => {
                self.superseded_end = None;
                return Ok(());
            }
            _ if saved_key.is_some() => return Ok(()),
            _ => {
                let content = self.adapter.receive(frame)?;
                step.events.extend(chat::child_events(id, content.events));
                return Ok(());
            }
        };
        let key = match saved_key {
            Some(key) => {
                if kind == "message_end" {
                    let _ = self.adapter.messages.close(message, Some(key));
                }
                key.to_owned()
            }
            None => self.adapter.messages.live(kind, message),
        };
        if kind == "message_end" && is_exchange_message(message) {
            self.superseded_end = late_superseded.then(|| ExchangeIdentity::new(message));
            if !older_than_history {
                self.pending_error = AssistantError::new(message, &key);
                self.last_exchange = Some(ExchangeIdentity::new(message));
            }
        }
        if saved_key.is_none() {
            self.append_message(id, message, &key, step);
        }
        Ok(())
    }

    pub(super) fn history(
        &mut self,
        id: &str,
        messages: &[Value],
        step: &mut Step,
    ) -> (Option<usize>, Vec<String>) {
        let mut last_exchange = None;
        let mut last_error = None;
        let mut history = MessageOccurrences::default();
        let mut keys = Vec::with_capacity(messages.len());
        let mut items = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if text(message, "role") == "user"
                && let Some(error) = last_error.take()
            {
                items.push(AssistantError::into_item(error));
            }
            let key = self.adapter.messages.saved(message, &mut history);
            if is_exchange_message(message) {
                last_exchange = Some(index);
                last_error = AssistantError::saved(message, &key);
            }
            items.extend(self.adapter.saved_items(message, &key));
            keys.push(key);
        }
        if !items.is_empty() {
            step.events.push(Event::SubagentHistory {
                id: id.into(),
                items,
            });
        }
        if let Some(index) = last_exchange {
            self.pending_error = last_error;
            self.last_exchange = Some(ExchangeIdentity::new(&messages[index]));
        }
        (last_exchange, keys)
    }

    fn append_message(&mut self, id: &str, message: &Value, key: &str, step: &mut Step) {
        step.events.extend(
            self.adapter
                .message_items(message, key)
                .into_iter()
                .map(|item| Event::SubagentItem {
                    id: id.into(),
                    item,
                }),
        );
    }

    pub(super) fn settle(
        &mut self,
        id: &str,
        status: ToolStatus,
        saved_error: Option<&str>,
        step: &mut Step,
    ) {
        if status == ToolStatus::Running {
            return;
        }
        self.pending_overlaps.clear();
        // Finished histories already rendered provider failures, including
        // replies saved before a child was stopped.
        if status == ToolStatus::Failed
            || self
                .pending_error
                .as_ref()
                .is_some_and(|error| saved_error == Some(error.key.as_str()))
        {
            self.report_error(id, step);
        } else {
            self.pending_error = None;
        }
    }

    fn report_error(&mut self, id: &str, step: &mut Step) {
        if let Some(error) = self.pending_error.take() {
            step.events.push(Event::SubagentItem {
                id: id.into(),
                item: error.into_item(),
            });
        }
    }
}

pub(super) fn child_exchange(frame: &Value) -> Option<&Value> {
    match text(frame, "type") {
        "message_end" => Some(&frame["message"]).filter(|message| is_exchange_message(message)),
        "agent_end" if !agent_continues(frame) => frame["messages"]
            .as_array()?
            .iter()
            .rev()
            .find(|message| is_exchange_message(message)),
        _ => None,
    }
}

pub(super) struct AssistantError {
    pub(super) key: String,
    reason: String,
    /// When its reply ended, for one read from history.
    at: Option<u64>,
}

/// When a saved `message` ended, or began where its end isn't recorded.
pub(super) fn message_time(message: &Value) -> Option<u64> {
    message["completedAt"]
        .as_u64()
        .or_else(|| message["timestamp"].as_u64())
}

impl AssistantError {
    pub(super) fn new(message: &Value, key: &str) -> Option<Self> {
        assistant_error_reason(message).map(|reason| Self {
            key: key.into(),
            reason: reason.into(),
            at: None,
        })
    }

    /// The failure a `message` read from history ended on.
    pub(super) fn saved(message: &Value, key: &str) -> Option<Self> {
        Self::new(message, key).map(|error| Self {
            at: message_time(message),
            ..error
        })
    }

    pub(super) fn with_key(key: String, reason: String) -> Self {
        Self {
            key,
            reason,
            at: None,
        }
    }

    pub(super) fn into_item(self) -> Item {
        let mut item = Item {
            // Buffered live frames can repeat an assistant reply from history.
            id: format!("{}:provider-error", self.key),
            role: Role::System,
            content: ItemContent::Text {
                text: self.reason,
                thinking: false,
                phase: Phase::Commentary,
            },
            started_at: None,
            at: self.at,
        };
        chat::failure::mark_provider_error(crate::agent::Provider::Omp, &mut item);
        item
    }
}

pub(super) fn omp_queue_hold(reason: &str) -> Option<super::QueueHold> {
    match chat::failure::Failure::parse(crate::agent::Provider::Omp, reason)
        .map(|failure| failure.kind)
    {
        Some(chat::failure::FailureKind::Authentication) => Some(super::QueueHold::SignIn),
        Some(
            chat::failure::FailureKind::AccountLimit | chat::failure::FailureKind::NoAllowance,
        ) => Some(super::QueueHold::Other),
        _ => None,
    }
}

pub(super) fn assistant_error_reason(message: &Value) -> Option<&str> {
    if text(message, "role") != "assistant" || text(message, "stopReason") != "error" {
        return None;
    }
    message["errorMessage"]
        .as_str()
        .filter(|message| !message.trim().is_empty())
}

pub(super) fn stream_message(frame: &Value) -> &Value {
    let partial = &frame["assistantMessageEvent"]["partial"];
    if partial.is_object() {
        return partial;
    }
    &frame["message"]
}

#[derive(Default)]
pub(super) struct MessageOccurrences(HashMap<String, HashMap<Option<u64>, usize>>);

impl MessageOccurrences {
    fn count(&mut self, role: &str, timestamp: Option<u64>) -> &mut usize {
        self.0
            .entry(role.into())
            .or_default()
            .entry(timestamp)
            .or_default()
    }

    fn advance(&mut self, role: &str, timestamp: Option<u64>) -> usize {
        let occurrence = self.count(role, timestamp);
        *occurrence += 1;
        *occurrence
    }

    /// The key of the next `message`, which tool results go without.
    pub(super) fn next_key(&mut self, message: &Value) -> String {
        let role = text(message, "role");
        if role == "toolResult" {
            return String::new();
        }
        let timestamp = message["timestamp"].as_u64();
        let occurrence = self.advance(role, timestamp);
        Self::key(role, timestamp, occurrence)
    }

    fn key(role: &str, timestamp: Option<u64>, occurrence: usize) -> String {
        let timestamp = timestamp.map_or_else(|| "missing".into(), |value| value.to_string());
        if occurrence == 1 {
            format!("{role}:{timestamp}")
        } else {
            format!("{role}:{timestamp}:occurrence:{occurrence}")
        }
    }
}

#[derive(Default)]
pub(super) struct MessageKeys {
    occurrences: MessageOccurrences,
    active: HashMap<String, ActiveMessage>,
}

pub(super) struct ActiveMessage {
    key: String,
    timestamp: Option<u64>,
}

impl ActiveMessage {
    fn matches_timestamp(&self, timestamp: Option<u64>) -> bool {
        !matches!((self.timestamp, timestamp), (Some(a), Some(b)) if a != b)
    }
}

impl MessageKeys {
    /// Whether a message of `message`'s role and time has been given a key.
    pub(super) fn holds(&self, message: &Value) -> bool {
        self.occurrences
            .0
            .get(text(message, "role"))
            .is_some_and(|times| times.contains_key(&message["timestamp"].as_u64()))
    }

    pub(super) fn saved(&mut self, message: &Value, history: &mut MessageOccurrences) -> String {
        let role = text(message, "role");
        if role == "toolResult" {
            return String::new();
        }
        let timestamp = message["timestamp"].as_u64();
        let count = history.advance(role, timestamp);
        // Count from the beginning of the snapshot on every replay, and
        // reserve its occurrences before live messages can follow this page.
        let live = self.occurrences.count(role, timestamp);
        *live = (*live).max(count);
        MessageOccurrences::key(role, timestamp, count)
    }

    fn close(&mut self, message: &Value, expected_key: Option<&str>) -> Option<String> {
        let role = text(message, "role");
        let timestamp = message["timestamp"].as_u64();
        if self.active.get(role).is_some_and(|active| {
            active.matches_timestamp(timestamp) && expected_key.is_none_or(|key| active.key == key)
        }) {
            return self.active.remove(role).map(|active| active.key);
        }
        None
    }

    pub(super) fn live(&mut self, kind: &str, message: &Value) -> String {
        let role = text(message, "role");
        if role == "toolResult" {
            return String::new();
        }
        let timestamp = message["timestamp"].as_u64();
        if kind == "message_end"
            && let Some(key) = self.close(message, None)
        {
            return key;
        }
        if kind == "message_update"
            && let Some(active) = self.active.get_mut(role)
            && active.matches_timestamp(timestamp)
        {
            active.timestamp = timestamp.or(active.timestamp);
            return active.key.clone();
        }
        let occurrence = self.occurrences.advance(role, timestamp);
        // RPC message IDs are only on live envelopes. Use the same identity
        // for live frames and saved messages even when responseId arrives late.
        let key = MessageOccurrences::key(role, timestamp, occurrence);
        if kind != "message_end" {
            let replaced = self.active.insert(
                role.into(),
                ActiveMessage {
                    key: key.clone(),
                    timestamp,
                },
            );
            if kind == "message_start" && replaced.is_some() {
                // Raw child events carry no ID to pair interleaved starts and
                // ends. A provider may also omit the end on an interrupted run.
                tracing::warn!(%role, ?timestamp, "Oh My Pi started a message before ending the previous one");
            }
        }
        key
    }
}
pub(super) fn content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.into();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
/// What OMP says a tool call was for.
///
/// A tool's registered name is the provider's own classification, so `bash` is
/// a shell command and `read` is a file read without anything here having to
/// interpret arguments. A name outside this set is left to the `Tool` fallback
/// rather than guessed at.
pub(super) fn call(name: &str, args: &Value) -> Option<Call> {
    let target = |key: &str, action: CommandAction| Call {
        command: text(args, key).into(),
        working_directory: String::new(),
        action,
    };
    match name {
        "bash" => Some(Call {
            command: text(args, "command").into(),
            working_directory: text(args, "cwd").into(),
            action: CommandAction::Run,
        }),
        "read" => Some(target("path", CommandAction::Read)),
        "grep" | "search" => Some(target("pattern", CommandAction::Search)),
        "glob" | "find" => Some(target("path", CommandAction::List)),
        _ => None,
    }
}
/// A tool call's arguments as the `Tool` fallback shows them.
pub(super) fn arguments(args: &Value) -> String {
    if args.is_null() {
        String::new()
    } else {
        args.to_string()
    }
}
/// The files an edit reports changing, one entry per path.
///
/// OMP's edit tool returns the unified diff it applied, split per path when it
/// touched several, which is what lets the view render the change itself rather
/// than a sentence about it. A result carrying no diff is not an edit and stays
/// with the `Tool` fallback.
pub(super) fn changes(details: &Value) -> Vec<FileChange> {
    match details["perFileResults"].as_array() {
        Some(results) => results.iter().filter_map(change).collect(),
        None => change(details).into_iter().collect(),
    }
}
pub(super) fn change(result: &Value) -> Option<FileChange> {
    if result["isError"].as_bool() == Some(true) {
        return None;
    }
    let diff = result["diff"].as_str().filter(|diff| !diff.is_empty())?;
    let path = result["path"].as_str().filter(|path| !path.is_empty())?;
    Some(FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        // A moved file reports the path it moved to, so the path it came from is
        // the one the result keeps aside.
        kind: match (result["sourcePath"].as_str(), text(result, "op")) {
            (Some(from), _) => ChangeKind::Renamed { from: from.into() },
            (None, "create") => ChangeKind::Added,
            (None, "delete") => ChangeKind::Deleted,
            (None, _) => ChangeKind::Updated,
        },
        diff: diff.into(),
        patch_too_large: false,
    })
}
/// OMP times a command against a monotonic clock, so its wall time arrives as a
/// fractional count of milliseconds.
pub(super) fn duration(details: &Value) -> Option<u64> {
    details["wallTimeMs"]
        .as_f64()
        .filter(|millis| millis.is_finite() && *millis >= 0.0)
        .map(|millis| millis.round() as u64)
}
/// The phase OMP recorded for a block of assistant text.
///
/// A text block carries the provider item it came from in `textSignature`, and
/// for the models that separate a turn's narration from its answer that
/// signature is a versioned JSON object holding the provider's own phase.
/// Models that sign text with an opaque blob, and models that do not sign text
/// at all, say nothing about the phase, and an unstated phase is the answer.
pub(super) fn phase(block: &Value) -> Phase {
    let signature = text(block, "textSignature");
    if !signature.starts_with('{') {
        return Phase::Final;
    }
    let Ok(signature) = serde_json::from_str::<Value>(signature) else {
        return Phase::Final;
    };
    if signature["v"].as_u64() != Some(1) || text(&signature, "phase") != "commentary" {
        return Phase::Final;
    }
    Phase::Commentary
}
/// The commands oh-my-pi lists, and the skills it lists among them.
///
/// A skill is listed as the command `skill:name` from the source `skill`.
/// It is one, in that oh-my-pi runs it from anywhere in a message rather than
/// only as the whole of one, so it is offered as a skill wherever the reader
/// is writing.
pub(super) fn commands(value: &Value) -> [Event; 2] {
    let mut commands = Vec::new();
    let mut skills = Vec::new();
    for command in value["commands"].as_array().into_iter().flatten() {
        let name = text(command, "name");
        let description = text(command, "description").into();
        match name.strip_prefix("skill:") {
            Some(skill) if command["source"] == "skill" && !skill.is_empty() => {
                skills.push(chat::Skill {
                    name: skill.into(),
                    description,
                    invocation: format!("/{name}"),
                });
            }
            _ => commands.push(chat::SlashCommand {
                name: name.into(),
                description,
            }),
        }
    }
    [Event::Commands(commands), Event::Skills(skills)]
}
pub(super) fn answer_value(answers: &[Answer]) -> String {
    answers
        .iter()
        .find(|answer| answer.field == "value")
        .and_then(|answer| answer.values.first())
        .cloned()
        .unwrap_or_default()
}

/// A reader's message names each file it went by path with on lines of its
/// own at its end (see `file_references`); the transcript shows those as the
/// files, after what the reader wrote.
pub(super) fn attached_files(items: &mut Vec<Item>) {
    let Some(position) = items.iter().position(|item| {
        matches!(
            item.content,
            ItemContent::Text {
                thinking: false,
                ..
            }
        )
    }) else {
        return;
    };
    let ItemContent::Text { text, .. } = &mut items[position].content else {
        return;
    };
    let (rest, files) = super::super::file_references::split_trailing(text);
    if files.is_empty() {
        return;
    }
    let kept = rest.len();
    text.truncate(kept);
    let id = items[position].id.clone();
    let files = files.into_iter().enumerate().map(|(number, file)| {
        let id = format!("{id}:file:{number}");
        // A stored image sent by its path is that numbered image again,
        // once this device's receipt and its file agree.
        let Some(label) = file
            .label
            .filter(|label| super::super::image_references::claims(label, &file.path))
        else {
            return super::super::file_references::item(id, file.path, None);
        };
        match super::super::image_references::restore(&label, &file.path) {
            Some(reference) => super::super::file_references::item(id, file.path, Some(reference)),
            None => {
                let mut item = super::super::file_references::item(id, String::new(), None);
                if let ItemContent::Image { description, .. } = &mut item.content {
                    *description = super::super::image_references::unverified(&label, &file.path);
                }
                item
            }
        }
    });
    if kept == 0 {
        items.splice(position..=position, files);
    } else {
        items.splice(position + 1..position + 1, files);
    }
}
