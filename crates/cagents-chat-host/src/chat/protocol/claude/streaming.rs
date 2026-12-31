//! Claude's active message assembly and incremental item projection.

use super::{
    Claude, MAX_PAYLOAD, MAX_PENDING, MAX_TOOLS, ScopedId, Step, WORKING, cacheable_tool_input,
    child_failure_item, command_content, content_text, required, string, text_item, tool_content,
};
use crate::chat::{CommandAction, Event, Item, ItemContent, Role, ToolStatus};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::Arc,
};

use super::streamed_input::StreamedInput;

#[cfg(test)]
mod tests;

const MAX_RECENT_STREAM_EVENTS: usize = 2048;

/// Ordinary stream UUIDs, in order of first receipt. Both collections
/// share the same ID bytes, and a duplicate does not extend its lifetime.
#[derive(Default)]
pub(super) struct StreamEventIds {
    known: HashSet<Arc<str>>,
    order: VecDeque<Arc<str>>,
}

impl StreamEventIds {
    pub(super) fn record(&mut self, id: &str) -> bool {
        if self.known.contains(id) {
            return false;
        }
        if self.order.len() == MAX_RECENT_STREAM_EVENTS
            && let Some(oldest) = self.order.pop_front()
        {
            self.known.remove(oldest.as_ref());
        }
        let id: Arc<str> = id.into();
        self.known.insert(Arc::clone(&id));
        self.order.push_back(id);
        true
    }
}

/// A content block of a message still streaming: the item it is, and for a
/// tool call, what its input says so far.
struct Block {
    item: Item,
    input: StreamedInput,
    /// Whether an assistant frame carried the block whole.
    carried: bool,
    /// Whether the call's block stopped. A call neither carried nor stopped
    /// when its message ended was cut off.
    stopped: bool,
}

/// One API message per parent scope. A future block owns its index without
/// a renderable body. Known blocks stay available after their block_stop
/// for the assistant carriers that upsert them.
struct ActiveMessage {
    id: String,
    blocks: HashMap<u64, Option<Block>>,
    /// Whether this message has reported exhausting the shared block budget.
    truncated: bool,
}

impl ActiveMessage {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            blocks: HashMap::new(),
            truncated: false,
        }
    }

    /// The tool calls this message began streaming and nothing settled,
    /// by item ID.
    fn unsettled_calls(self) -> impl Iterator<Item = String> {
        self.blocks
            .into_values()
            .flatten()
            .filter(|block| {
                !block.carried
                    && !block.stopped
                    && matches!(block.item.content, ItemContent::Tool { .. })
            })
            .map(|block| block.item.id)
    }

    fn shrink_sparse_blocks(&mut self) {
        // Open streams share the block limit. A stream that has released most
        // indices should also release its table before other streams grow.
        self.blocks.shrink_to((self.blocks.len() * 2).max(16));
    }
}

enum BlockStart<'a> {
    Stored(Option<&'a Block>),
    Truncated { warn: bool },
}

#[derive(Default)]
pub(super) struct ActiveMessages {
    by_parent: HashMap<String, ActiveMessage>,
    block_count: usize,
    /// The prose of the main conversation's last response, by item ID, that
    /// Claude Code gave up on. It leaves once something takes its place.
    abandoned: Vec<String>,
}

impl ActiveMessages {
    /// Drops active streams except those whose parent scope matches `keep`,
    /// keeping `block_count` in sync with the retained streams.
    pub(super) fn retain_parents(&mut self, keep: impl Fn(&str) -> bool) {
        self.by_parent.retain(|parent, _| keep(parent));
        self.block_count = self
            .by_parent
            .values()
            .map(|message| message.blocks.len())
            .sum();
    }

    /// Starts `parent`'s message `id`, returning the unsettled tool calls
    /// of the message it displaces, if any.
    fn start<'a>(
        &mut self,
        parent: &str,
        id: Result<&'a str, String>,
    ) -> Result<(&'a str, Vec<String>), String> {
        if self.by_parent.len() >= MAX_PENDING && !self.by_parent.contains_key(parent) {
            return Err("Too many simultaneous Claude streams".into());
        }
        let id = id?;
        let mut displaced = Vec::new();
        if let Some(message) = self.by_parent.get_mut(parent) {
            // A duplicate start leaves its existing indices intact.
            if message.id != id {
                self.block_count -= message.blocks.len();
                displaced
                    .extend(std::mem::replace(message, ActiveMessage::new(id)).unsettled_calls());
            }
        } else {
            self.by_parent.insert(parent.into(), ActiveMessage::new(id));
        }
        Ok((id, displaced))
    }

    fn start_block(
        &mut self,
        parent: &str,
        index: Option<u64>,
        build: impl FnOnce(&str, u64) -> Option<Block>,
    ) -> Result<BlockStart<'_>, &'static str> {
        use std::collections::hash_map::Entry;

        let message = self
            .by_parent
            .get_mut(parent)
            .ok_or("Claude block arrived before message_start")?;
        let index = index.ok_or("Claude block has no index")?;
        let slot = match message.blocks.entry(index) {
            // A replacement already owns one unit of the budget. A restart
            // of the same call is still the call its assistant frame carried.
            Entry::Occupied(mut entry) => {
                let carried = entry
                    .get()
                    .as_ref()
                    .filter(|block| block.carried)
                    .map(|block| block.item.id.clone());
                let mut block = build(&message.id, index);
                if let Some(block) = &mut block {
                    block.carried = carried.is_some_and(|id| id == block.item.id);
                }
                entry.insert(block);
                entry.into_mut()
            }
            Entry::Vacant(entry) if self.block_count < MAX_TOOLS => {
                self.block_count += 1;
                entry.insert(build(&message.id, index))
            }
            Entry::Vacant(_) => {
                let warn = !std::mem::replace(&mut message.truncated, true);
                return Ok(BlockStart::Truncated { warn });
            }
        };
        Ok(BlockStart::Stored(slot.as_ref()))
    }

    fn stop_block(
        &mut self,
        parent: &str,
        index: Option<u64>,
    ) -> Result<Option<&Block>, &'static str> {
        let message = self
            .by_parent
            .get_mut(parent)
            .ok_or("Claude block stop arrived before message_start")?;
        let index = index.ok_or("Claude block stop has no index")?;
        if message.blocks.get(&index).is_some_and(Option::is_none) {
            message.blocks.remove(&index);
            self.block_count -= 1;
            message.shrink_sparse_blocks();
            return Ok(None);
        }
        let block = message.blocks.get_mut(&index).and_then(Option::as_mut);
        Ok(block.map(|block| {
            // What the stop says of the call settles it, or removes it.
            block.stopped = true;
            &*block
        }))
    }

    /// Whether `parent`'s message is still being written.
    pub(super) fn is_open(&self, parent: &str) -> bool {
        self.by_parent.contains_key(parent)
    }

    /// Ends `parent`'s message, returning the tool calls it began that
    /// nothing settled.
    #[must_use]
    fn stop(&mut self, parent: &str) -> Vec<String> {
        if parent.is_empty() {
            self.abandoned.clear();
        }
        let Some(message) = self.by_parent.remove(parent) else {
            return Vec::new();
        };
        self.block_count -= message.blocks.len();
        message.unsettled_calls().collect()
    }

    /// The prose of `parent`'s message that never gets an assistant frame,
    /// by item ID, as Claude Code marks the stop of a response it cut short.
    /// A stop without the marker says nothing of its blocks.
    fn abandoned_prose(&self, parent: &str, marker: &Value) -> Vec<String> {
        let (Some(message), Some(from)) = (
            self.by_parent.get(parent),
            marker["from_block_index"].as_u64(),
        ) else {
            return Vec::new();
        };
        if message.id != string(marker, "api_message_id") {
            return Vec::new();
        }
        message
            .blocks
            .iter()
            .filter(|(index, _)| **index >= from)
            .filter_map(|(_, block)| block.as_ref())
            .filter(|block| {
                !block.carried && matches!(block.item.content, ItemContent::Text { .. })
            })
            .map(|block| block.item.id.clone())
            .collect()
    }

    /// Records that an assistant frame carried `parent`'s block `id` whole.
    pub(super) fn carried(&mut self, parent: &str, id: &str) {
        if let Some(message) = self.by_parent.get_mut(parent) {
            for block in message.blocks.values_mut().flatten() {
                if block.item.id == id {
                    block.carried = true;
                }
            }
        }
    }

    pub(super) fn remove_items(&mut self, parent: &str, ids: &[String]) {
        if !ids.is_empty()
            && let Some(message) = self.by_parent.get_mut(parent)
        {
            let before = message.blocks.len();
            message.blocks.retain(|_, block| {
                block
                    .as_ref()
                    .is_none_or(|block| !ids.contains(&block.item.id))
            });
            let removed = before - message.blocks.len();
            if removed != 0 {
                self.block_count -= removed;
                message.shrink_sparse_blocks();
            }
        }
    }

    pub(super) fn items(&self, parent: &str, id: &str) -> impl Iterator<Item = (u64, &Item)> {
        self.by_parent
            .get(parent)
            .filter(|message| message.id == id)
            .into_iter()
            .flat_map(|message| &message.blocks)
            .filter_map(|(&index, block)| block.as_ref().map(|block| (index, &block.item)))
    }

    #[cfg(test)]
    pub(super) fn message_id(&self, parent: &str) -> Option<&str> {
        self.by_parent
            .get(parent)
            .map(|message| message.id.as_str())
    }
}

enum ToolProjection {
    Command(CommandAction),
    Changes,
    Raw,
}

impl ToolProjection {
    fn of(name: &str) -> Self {
        match name {
            "Bash" => Self::Command(CommandAction::Run),
            "Read" => Self::Command(CommandAction::Read),
            "Grep" => Self::Command(CommandAction::Search),
            "Glob" => Self::Command(CommandAction::List),
            "Edit" | "MultiEdit" | "Write" => Self::Changes,
            _ => Self::Raw,
        }
    }
}

/// A streaming tool call as the view is shown it while its input arrives.
///
/// How a call is presented depends on its whole input, which only exists once
/// its block stops. A row that read "Called Bash" while a command streamed and
/// "Ran cargo test" once it stopped would change what it says it did, so a call
/// whose name settles its verb takes that form from its first fragment, filled
/// with whatever of its input has arrived. An edit's verb depends on what it
/// replaces, so it is an edit not yet described; any other call is shown as
/// the tool call it stays.
fn streamed(item: &Item, input: &StreamedInput, cwd: &Path) -> Item {
    let ItemContent::Tool { name, .. } = &item.content else {
        return item.clone();
    };
    // Only the presentation is new: the call's raw input, which a command
    // row does not carry, is not copied for every fragment.
    let shown = |content| Item {
        started_at: item.started_at,
        id: item.id.clone(),
        role: item.role,
        content,
        at: item.at,
    };
    let action = match ToolProjection::of(name) {
        ToolProjection::Command(action) => action,
        ToolProjection::Changes => {
            return shown(ItemContent::Changes {
                changes: Vec::new(),
                status: ToolStatus::Running,
            });
        }
        ToolProjection::Raw => return item.clone(),
    };
    let mut content = match tool_content(name, input.value(), cwd) {
        content @ ItemContent::Command { .. } => content,
        _ => command_content(
            String::new(),
            String::new(),
            cwd.to_string_lossy().into_owned(),
            action,
        ),
    };
    // Where a shell command runs is said once it is whole, when its block
    // stops or its assistant frame arrives; see `Item::being_written`.
    if let ItemContent::Command {
        action: CommandAction::Run,
        working_directory,
        ..
    } = &mut content
    {
        working_directory.clear();
    }
    shown(content)
}

impl Claude {
    /// Ends `parent`'s streaming message, if one is open.
    pub(super) fn end_stream(&mut self, parent: &str, step: &mut Step) {
        let calls = self.streams.stop(parent);
        self.discard_unfinished_calls(parent, calls, step);
    }

    /// Something new answers in place of a response that was cut short, so
    /// what that one had written goes. Nothing does after a Stop or a last
    /// failure, and there it stays.
    pub(super) fn discard_abandoned(&mut self, step: &mut Step) {
        let ids = std::mem::take(&mut self.streams.abandoned);
        if !ids.is_empty() {
            step.events.push(Event::ItemsRemoved { ids });
        }
    }

    /// A tool call whose message ended, or was replaced by a retried
    /// request, before its block stopped or an assistant frame carried it
    /// was cut off while the model wrote it. It never ran, and its row
    /// would otherwise stay "running" with as much of its input as had
    /// arrived, often none, for as long as the conversation stays open.
    fn discard_unfinished_calls(&mut self, parent: &str, ids: Vec<String>, step: &mut Step) {
        // A call whose result arrived ran, however its stream ended.
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| !Self::completed_tool(&self.tools, Some(parent), id))
            .collect();
        if ids.is_empty() {
            return;
        }
        // Inside `stream` a child's events are routed after the fact; a
        // child's removal is already in its routed form, which routing keeps.
        step.events.push(if parent.is_empty() {
            Event::ItemsRemoved { ids }
        } else {
            Event::SubagentItemsRemoved {
                id: parent.into(),
                ids,
            }
        });
    }

    pub(super) fn stream(&mut self, frame: &Value, step: &mut Step) -> Result<(), String> {
        let event = &frame["event"];
        let parent = string(frame, "parent_tool_use_id");
        match required(event, "type")? {
            "message_start" => {
                let (id, displaced) = self
                    .streams
                    .start(parent, required(&event["message"], "id"))?;
                self.discard_unfinished_calls(parent, displaced, step);
                if parent.is_empty() {
                    self.discard_abandoned(step);
                    self.confirm_root_message(frame, id, step);
                    self.update_usage(&event["message"]["usage"], step);
                    self.observe_request(&event["message"]["usage"], step);
                    self.status(true, WORKING, step);
                } else {
                    // Only actual new child API activity clears a retryable
                    // child failure; an unrelated background notice cannot.
                    let resumed_status = self
                        .unconfirmed_agents
                        .remove(parent)
                        .then_some(ToolStatus::Running);
                    if let Some(status) = resumed_status {
                        self.set_represented_status(parent, status);
                    }
                    step.events.push(Event::Subagent {
                        id: parent.into(),
                        kind: String::new(),
                        description: String::new(),
                        status: resumed_status,
                        background: None,
                        model: None,
                        waiting: Some(false),
                        detail: Some(String::new()),
                    });
                }
            }
            "content_block_start" => {
                let block = &event["content_block"];
                let block_type = required(block, "type")?;
                // Overflow still requires valid known protocol fields.
                if matches!(block_type, "tool_use" | "server_tool_use") {
                    required(block, "id")?;
                    required(block, "name")?;
                }
                let index = event["index"].as_u64();
                match self.streams.start_block(parent, index, |message, index| {
                    let item = match block_type {
                        "text" => text_item(
                            format!("{message}:{index}"),
                            Role::Assistant,
                            string(block, "text").into(),
                            false,
                        ),
                        "thinking" => text_item(
                            format!("{message}:{index}"),
                            Role::Assistant,
                            string(block, "thinking").into(),
                            true,
                        ),
                        "redacted_thinking" => text_item(
                            format!("{message}:{index}"),
                            Role::Assistant,
                            "[Redacted thinking]".into(),
                            true,
                        ),
                        "tool_use" | "server_tool_use" => Item {
                            id: string(block, "id").into(),
                            role: Role::Assistant,
                            content: ItemContent::Tool {
                                name: cagents::agent_execution::schedule::native_name(string(
                                    block, "name",
                                ))
                                .into(),
                                input: String::new(),
                                output: String::new(),
                                status: ToolStatus::Running,
                            },
                            started_at: None,
                            at: None,
                        },
                        _ => return None,
                    };
                    Some(Block {
                        item,
                        input: StreamedInput::default(),
                        carried: false,
                        stopped: false,
                    })
                })? {
                    BlockStart::Truncated { warn } => {
                        if warn {
                            step.events.push(Event::Error {
                                message: "Claude message has too many streaming blocks; its remaining blocks appear as each completes".into(),
                                fatal: false,
                            });
                        }
                    }
                    BlockStart::Stored(None) => {
                        self.warn_unknown("stream content", block_type);
                        if parent.is_empty() {
                            self.turn_unsupported_content = true;
                        }
                    }
                    BlockStart::Stored(Some(block)) => {
                        if parent.is_empty() {
                            self.turn_visible_content = true;
                        }
                        if !matches!(&block.item.content, ItemContent::Tool { .. })
                            || !Self::completed_tool(&self.tools, Some(parent), &block.item.id)
                        {
                            step.events.push(Event::Item(streamed(
                                &block.item,
                                &block.input,
                                &self.cwd,
                            )));
                        }
                    }
                }
            }
            "content_block_delta" => {
                let stream = self
                    .streams
                    .by_parent
                    .get_mut(parent)
                    .ok_or("Claude delta arrived before message_start")?;
                let index = event["index"].as_u64().ok_or("Claude delta has no index")?;
                let delta = &event["delta"];
                let delta_type = required(delta, "type")?;
                let block = stream.blocks.get_mut(&index);
                if matches!(block, Some(None)) {
                    return Ok(());
                }
                if matches!(delta_type, "signature_delta" | "citations_delta") {
                    return Ok(());
                }
                let payload_field = match delta_type {
                    "text_delta" => "text",
                    "thinking_delta" => "thinking",
                    "input_json_delta" => "partial_json",
                    other => {
                        self.warn_unknown("stream delta", other);
                        return Ok(());
                    }
                };
                // A discarded known block still requires a well-formed known
                // delta. Only an explicitly ignored future block bypasses its
                // payload, above; budget truncation must not hide corruption.
                if !delta[payload_field].is_string() {
                    return Err(if delta_type == "input_json_delta" {
                        "Claude tool input delta has no string payload"
                    } else {
                        "Claude text delta has no string payload"
                    }
                    .into());
                }
                let Some(Some(Block {
                    item,
                    input: streamed_input,
                    ..
                })) = block
                else {
                    if stream.truncated {
                        return Ok(());
                    }
                    return Err("Claude delta arrived without its content block".into());
                };
                if matches!(&item.content, ItemContent::Tool { .. })
                    && Self::completed_tool(&self.tools, Some(parent), &item.id)
                {
                    return Ok(());
                }
                match (&mut item.content, delta_type) {
                    (ItemContent::Text { text, thinking, .. }, "text_delta" | "thinking_delta") => {
                        let value = delta[if *thinking { "thinking" } else { "text" }]
                            .as_str()
                            .ok_or("Claude text delta has no string payload")?;
                        if text.len().saturating_add(value.len()) > MAX_PAYLOAD {
                            return Err("Claude streamed text exceeds the 30 MiB item limit".into());
                        }
                        text.push_str(value);
                        step.events.push(Event::TextDelta {
                            id: item.id.clone(),
                            role: Role::Assistant,
                            thinking: *thinking,
                            delta: value.into(),
                        });
                    }
                    (ItemContent::Tool { name, input, .. }, "input_json_delta") => {
                        let value = string(delta, "partial_json");
                        if input.len().saturating_add(value.len()) > MAX_PAYLOAD {
                            return Err(
                                "Claude streamed tool input exceeds the 30 MiB item limit".into()
                            );
                        }
                        let offset = input.len();
                        input.push_str(value);
                        let projection = ToolProjection::of(name);
                        if parent.is_empty() && matches!(projection, ToolProjection::Raw) {
                            step.events.push(Event::ToolInputDelta {
                                id: item.id.clone(),
                                offset,
                                delta: value.into(),
                            });
                        } else {
                            if matches!(projection, ToolProjection::Command(_)) {
                                streamed_input.push(value);
                            }
                            step.events.push(Event::Item(streamed(
                                item,
                                streamed_input,
                                &self.cwd,
                            )));
                        }
                    }
                    (_, other) => step.events.push(Event::Error {
                        message: format!("Unsupported Claude stream delta {other}"),
                        fatal: false,
                    }),
                }
            }
            "content_block_stop" => {
                let Some(block) = self.streams.stop_block(parent, event["index"].as_u64())? else {
                    return Ok(());
                };
                let mut item = block.item.clone();
                if Self::completed_tool(&self.tools, Some(parent), &item.id) {
                    return Ok(());
                }
                if let ItemContent::Tool { name, input, .. } = &item.content {
                    let key = ScopedId::new(Some(parent), &item.id);
                    // A command, a search or an edit always has input; a call
                    // of one that stops with none was cut off before any of
                    // it arrived.
                    let needs_input = !matches!(ToolProjection::of(name), ToolProjection::Raw);
                    let parsed = if input.is_empty() {
                        (!needs_input).then_some(Value::Null)
                    } else {
                        serde_json::from_str::<Value>(input).ok()
                    };
                    let Some(parsed) = parsed else {
                        // An assistant frame that carried the call whole
                        // already settled its row.
                        if block.carried {
                            return Ok(());
                        }
                        // Claude Code closes a block cut off by a retried
                        // request with a synthetic stop. Its call was
                        // discarded, never run, so it leaves the transcript.
                        let ids = vec![item.id.clone()];
                        self.forget_tool(&key);
                        self.streams.remove_items(parent, &ids);
                        step.events.push(Event::ItemsRemoved { ids });
                        return Ok(());
                    };
                    // Classification needs the whole input, so the fragments
                    // had accumulated as a plain tool call. Compare with the
                    // projection the view last saw while the call streamed.
                    if parent.is_empty() {
                        self.shell_place.saw(&item.id, name, &parsed, &self.cwd);
                    }
                    let content = tool_content(name, &parsed, &self.cwd);
                    // An assistant carrier usually writes the complete input
                    // before the stop. Without one, seal the appended chunks
                    // into the same layout that transcript replay produces.
                    let seal_input = parent.is_empty()
                        && !input.is_empty()
                        && matches!(ToolProjection::of(name), ToolProjection::Raw)
                        && !self
                            .tools
                            .contains_key(&ScopedId::new(Some(parent), &item.id));
                    let publish = seal_input
                        || streamed(&block.item, &block.input, &self.cwd).content != content;
                    if cacheable_tool_input(&parsed)? {
                        self.remember_tool_input(Some(parent), &item.id, &parsed);
                    }
                    if matches!(content, ItemContent::Changes { .. }) {
                        self.edit_tools
                            .insert(ScopedId::new(Some(parent), &item.id), name.clone());
                    }
                    item.content = content;
                    if publish {
                        step.events.push(Event::Item(item.clone()));
                    }
                    self.tool(Some(parent), &item);
                }
            }
            "message_delta" => {
                if parent.is_empty() {
                    self.update_usage(&event["usage"], step);
                }
            }
            "message_stop" => {
                let abandoned = self
                    .streams
                    .abandoned_prose(parent, &frame["abandoned_blocks"]);
                self.end_stream(parent, step);
                if parent.is_empty() {
                    self.streams.abandoned = abandoned;
                }
            }
            "ping" => {}
            "error" => {
                let message = content_text(&event["error"]);
                if !parent.is_empty() {
                    // Transient child detail is cleared by terminal task
                    // notifications. Keep explicit API failures in that child's
                    // transcript as well, with the same exact original cause.
                    step.events.push(Event::Item(child_failure_item(
                        frame,
                        "stream-error",
                        message.clone(),
                    )));
                }
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
            other => self.warn_unknown("stream event", other),
        }
        Ok(())
    }
}
