use super::*;

/// Gives the items read from the transcript's `record` the time it was
/// written. Reading it back is not when they came.
fn date(events: &mut [Event], record: &Value) {
    let Some(at) = super::super::recorded_at(record) else {
        return;
    };
    for event in events {
        if let Event::Item(item) | Event::SubagentItem { item, .. } = event {
            item.at.get_or_insert(at);
        }
    }
}

impl Claude {
    /// The listed model a turn running on `model` is on. A turn names the
    /// full ID it runs on, `claude-opus-5-5`, while the list offers aliases
    /// that resolve to it, such as `default` and `opus`. The model already
    /// chosen keeps its place when it resolves there, so choosing Opus goes
    /// on showing Opus; otherwise the first listed model that resolves there
    /// stands for it. A model the list does not name is shown as it is.
    pub(super) fn listed<'a>(&'a self, model: &'a str) -> &'a str {
        let resolves = |id: &str| self.resolved.get(id).is_some_and(|full| full == model);
        if self.models.iter().any(|listed| listed.id == model) {
            return model;
        }
        if let Some(selected) = self.selected.as_deref().filter(|id| resolves(id)) {
            return selected;
        }
        self.models
            .iter()
            .map(|listed| listed.id.as_str())
            .find(|id| resolves(id))
            .unwrap_or(model)
    }

    pub(super) fn metadata(&mut self, data: &Value, step: &mut Step) {
        if let Some(version) = data["claude_code_version"].as_str() {
            self.async_input = supports_async_input(version);
            self.side_questions = supports_side_questions(version);
            self.naming.connected(version);
            self.spares_background = spares_background(version);
            self.moves_commands = waiting_command::moves_commands(version);
        }
        if let Some(models) = data["models"].as_array() {
            self.models = models.iter().filter_map(Model::from_claude).collect();
            Model::resolve_claude_labels(&mut self.models, models);
            self.resolved_labels = models
                .iter()
                .filter_map(|model| {
                    let id = model["resolvedModel"].as_str()?;
                    Some((id.to_owned(), Model::claude_model_label(models, id)))
                })
                .collect();
            self.resolved = models
                .iter()
                .filter_map(|model| {
                    Some((
                        model["value"].as_str()?.to_owned(),
                        model["resolvedModel"].as_str()?.to_owned(),
                    ))
                })
                .collect();
        }
        if let Some(commands) = data["commands"].as_array() {
            let mut authored = HashSet::new();
            let mut marked = false;
            self.aliases.clear();
            self.commands = commands
                .iter()
                .filter_map(|c| {
                    let name: String = c["name"].as_str()?.trim_start_matches('/').into();
                    marked |= c.get("builtin").is_some();
                    for alias in c["aliases"].as_array().into_iter().flatten() {
                        if let Some(alias) = alias.as_str() {
                            self.aliases
                                .insert(alias.trim_start_matches('/').into(), name.clone());
                        }
                    }
                    if c["builtin"].as_bool() != Some(true) {
                        authored.insert(name.clone());
                    }
                    Some(SlashCommand {
                        name,
                        description: string(c, "description").into(),
                    })
                })
                .collect();
            if !marked {
                authored.clear();
            }
            self.authored = authored;
        } else if let Some(commands) = data["slash_commands"].as_array() {
            // The turn's own list names the commands without describing
            // them, so a description the session already gave is kept. A
            // command listed both by its name and by an alias of it is one.
            let described = std::mem::take(&mut self.commands);
            for listed in commands.iter().filter_map(Value::as_str) {
                let name = self.shown(listed);
                if self.commands.iter().any(|known| known.name == name) {
                    continue;
                }
                let description = described
                    .iter()
                    .find(|known| known.name == name)
                    .map(|known| known.description.clone())
                    .unwrap_or_default();
                self.commands.push(SlashCommand {
                    name: name.into(),
                    description,
                });
            }
        }
        if let Some(skills) = data["skills"].as_array() {
            self.skills = skills
                .iter()
                .filter_map(Value::as_str)
                .map(|name| self.shown(name).to_owned())
                .collect();
        }
        let terminal = data["terminal_slash_commands"].as_array();
        self.commands.retain(|c| {
            // The CLI refuses `/btw` as a prompt here; cagents asks it with
            // the native side question instead.
            !matches!(c.name.as_str(), "resume" | "fork" | "btw")
                && !terminal.is_some_and(|commands| {
                    commands.iter().any(|v| v.as_str() == Some(c.name.as_str()))
                })
        });
        if let Some(model) = data["model"].as_str() {
            self.observe_context_model(model, step);
            self.selected = Some(self.listed(model).to_owned());
            self.running = Some(
                self.resolved
                    .get(model)
                    .map_or(model, String::as_str)
                    .to_owned(),
            );
            self.running_reasoning = self.reasoning.clone();
        }
        let active = self
            .running
            .as_ref()
            .filter(|id| {
                !matches!(
                    id.as_str(),
                    "default" | "opus" | "sonnet" | "haiku" | "opusplan"
                )
            })
            .map(|id| {
                let label = self
                    .resolved_labels
                    .get(id)
                    .cloned()
                    .or_else(|| {
                        self.models
                            .iter()
                            .find(|model| model.id == *id)
                            .map(|model| model.label.clone())
                    })
                    .unwrap_or_else(|| id.clone());
                let mut aliases: Vec<_> = self
                    .resolved
                    .iter()
                    .filter(|&(_alias, resolved)| resolved == id)
                    .map(|(alias, _resolved)| alias.clone())
                    .collect();
                aliases.sort_unstable();
                aliases.dedup();
                chat::ActiveModel {
                    id: id.clone(),
                    label,
                    reasoning: self.running_reasoning.clone(),
                    default_reasoning: None,
                    aliases,
                }
            });
        step.events.push(Event::ActiveModel(active));
        step.events.extend([
            Event::Models {
                acp_reasoning_observed: None,
                models: self.models.clone(),
                selected: self.selected.clone(),
                reasoning: self.reasoning.clone(),
            },
            Event::Commands(
                self.commands
                    .iter()
                    .filter(|c| !self.is_skill(&c.name))
                    .cloned()
                    .collect(),
            ),
            Event::Skills(
                self.commands
                    .iter()
                    .filter(|c| self.is_skill(&c.name))
                    .map(|c| Skill {
                        name: c.name.clone(),
                        description: c.description.clone(),
                        invocation: format!("/{}", c.name),
                    })
                    .collect(),
            ),
            Event::Capabilities(self.capabilities()),
        ]);
    }
    /// The name Claude Code shows for a command a turn's list names.
    pub(super) fn shown<'a>(&'a self, listed: &'a str) -> &'a str {
        let listed = listed.trim_start_matches('/');
        self.aliases.get(listed).map_or(listed, String::as_str)
    }
    /// Whether a listed command is a skill: a prompt the model can be pointed
    /// at from anywhere in a message, which Claude Code runs through its Skill
    /// tool, rather than a command it only runs as the whole of one.
    ///
    /// Claude Code lists its skills among its slash commands and names them
    /// apart only when a turn begins, and that list leaves out some the model
    /// can still be pointed at: a command in `.claude/commands`, and a skill
    /// without a description. So a command is also a skill when the latest
    /// described list does not mark it as Claude Code's own, as the user's,
    /// the project's and plugins' are, including one added mid-session. A
    /// command neither list vouches for stays a command, which is only ever
    /// offered where Claude Code acts on it, and so does every command of a
    /// list without the mark, which cannot tell `/clear` from a skill.
    ///
    /// An MCP server's prompt is shown as `server:prompt (MCP)` until a turn
    /// lists it as `mcp__server__prompt`; neither is ever a skill. A server
    /// reached over HTTP may show a prompt by its bare name, which nothing
    /// tells apart from a skill.
    ///
    /// A skill its author keeps from the model (`disable-model-invocation`)
    /// is still listed as one, and Claude Code refuses it when the model
    /// asks for it mid-message; nothing in the session tells it apart.
    pub(super) fn is_skill(&self, name: &str) -> bool {
        if name.starts_with("mcp__") || name.ends_with(" (MCP)") {
            return false;
        }
        self.skills.contains(name) || self.authored.contains(name)
    }
    pub(super) fn message(&mut self, frame: &Value, step: &mut Step) -> Result<(), String> {
        self.message_with_tools(frame, step, false)
    }
    pub(super) fn replay_history_page(
        &mut self,
        records: &[HistoryRecord],
    ) -> Result<Step, String> {
        self.replay_history_from(records, 0).map(|(step, _)| step)
    }
    /// Replays `records` as [`Self::replay_history_page`] does, and says
    /// where among its events those of the record at `mark` begin.
    pub(super) fn replay_history_from(
        &mut self,
        records: &[HistoryRecord],
        mark: usize,
    ) -> Result<(Step, usize), String> {
        // An indexed page already accounts for superseded records and strips
        // `supersedes` from its frames. Validate every message before replay
        // can update correlation or overwrite cached tool bodies.
        let mut indexed_calls = HashMap::new();
        let messages = records
            .iter()
            .map(|record| {
                if record.gap.is_some() {
                    return Ok(None);
                }
                let carrier = required(&record.frame, "uuid")?;
                if self.retracted.contains(carrier) {
                    return Ok(None);
                }
                PreparedMessage::prepare(
                    &record.frame,
                    carrier,
                    Some(record),
                    true,
                    &mut indexed_calls,
                )
                .map(Some)
            })
            .collect::<Result<Vec<_>, String>>()?;
        // The latest results are read for first: how the last commands ended
        // matters most.
        self.saved_outputs.begin();
        for (record, message) in records.iter().zip(&messages).rev() {
            if message.is_some() {
                self.read_saved_outputs(&record.frame);
            }
        }
        let mut step = Step::default();
        let mut marked = None;
        for (index, (record, message)) in records.iter().zip(messages).enumerate() {
            if index == mark {
                marked = Some(step.events.len());
            }
            if let Some(gap) = record.gap {
                step.events
                    .push(Event::Item(gap_item(gap, !self.history_only)));
                continue;
            }
            if let Some(message) = message {
                let start = step.events.len();
                self.apply_message(message, &mut step, true, false);
                date(&mut step.events[start..], &record.frame);
                if let Some(notice) = record.stop_notice {
                    for event in &mut step.events[start..] {
                        if let Event::Item(item) = event {
                            chat::explain_stop(item, notice);
                        }
                    }
                }
                if record.steered {
                    for event in &mut step.events[start..] {
                        if let Event::Item(item) = event {
                            item.set_steered(true);
                        }
                    }
                }
            }
            step.events.extend(
                record
                    .stop_markers
                    .iter()
                    .map(|id| Event::Item(chat::stopped_notice(id.clone()))),
            );
        }
        // Claude Code records any stop as the person's; who made it is kept
        // by the marker the live stop left, which these share.
        let causes = self.stop_causes();
        super::super::stop_causes::attribute(
            causes,
            step.events.iter_mut().filter_map(|event| match event {
                Event::Item(item) => Some(item),
                _ => None,
            }),
        );
        let marked = marked.unwrap_or(step.events.len());
        Ok((step, marked))
    }

    /// Who stopped the conversation's turns, as cagents kept it.
    pub(super) fn stop_causes(&mut self) -> &super::super::stop_causes::Causes {
        let root = self.saved_root.as_deref();
        self.stop_causes
            .get_or_load(self.session_id.as_deref(), |session| {
                super::super::stop_causes::load_claude(root, Some(session))
            })
    }

    /// See [`crate::chat::protocol::Adapter::remember_stop`].
    pub(super) fn keep_stop_cause(&mut self, marker: &str, by: &chat::StopCause) {
        let root = self.saved_root.as_deref();
        let source = self.saved_source.as_ref();
        self.stop_causes.remember(
            self.session_id.as_deref(),
            marker,
            by,
            "Claude",
            |session| {
                if let Some(root) = root {
                    super::super::stop_causes::save_claude(root, session, marker, by, source)?;
                }
                Ok(())
            },
        );
    }
    pub(super) fn message_with_tools(
        &mut self,
        frame: &Value,
        step: &mut Step,
        history: bool,
    ) -> Result<(), String> {
        let carrier = required(frame, "uuid")?;
        if self.retracted.contains(carrier) {
            return Ok(());
        }
        // Capture provenance before retractions. A replayed answer is not
        // evidence that a blocked child resumed.
        let fresh_live_carrier = !history
            && !self.carrier_items.contains_key(carrier)
            && self.recovered_tail_base(carrier).is_none();
        self.retract(&frame["supersedes"], step)?;
        let message = PreparedMessage::prepare(frame, carrier, None, history, &mut HashMap::new())?;
        // Saved history is read for ahead, latest results first.
        if !history {
            self.saved_outputs.begin();
            self.read_saved_outputs(frame);
        }
        let start = step.events.len();
        self.apply_message(message, step, history, fresh_live_carrier);
        if history {
            date(&mut step.events[start..], frame);
        }
        Ok(())
    }
    /// Reads the outputs `frame`'s results say Claude Code saved, for
    /// [`Self::apply_message`] to show.
    pub(super) fn read_saved_outputs(&mut self, frame: &Value) {
        // A transcript and the wire spell the conversation's ID differently.
        let session = frame["sessionId"]
            .as_str()
            .or_else(|| frame["session_id"].as_str())
            .or(self.session_id.as_deref());
        self.saved_outputs.read(frame, session);
    }
    pub(super) fn apply_message(
        &mut self,
        message: PreparedMessage<'_>,
        step: &mut Step,
        history: bool,
        fresh_live_carrier: bool,
    ) {
        let PreparedMessage {
            frame,
            carrier,
            indexed,
            role,
            mut content,
        } = message;
        let child = frame["parent_tool_use_id"]
            .as_str()
            .filter(|id| !id.is_empty());
        // Indexed main history carries its own stop evidence, even when it is
        // replayed while a new turn is accumulating live refusals.
        let track_refusals = !history || child.is_some();
        if !history {
            self.observe_schedule(frame);
        }
        if child.is_none() {
            self.login.said(None);
        }
        let event_start = step.events.len();
        let mut global_task_removals = Vec::new();
        let mut retired_agents = Vec::new();
        if matches!(content, MessageContent::Stop) {
            let id = frame["message"]["id"].as_str().unwrap_or(carrier);
            let mut marker = chat::stopped_notice(format!("{id}:0"));
            self.track_carrier(carrier, vec![marker.id.clone()], child);
            if track_refusals {
                self.settle_stopped_calls(child, step);
            }
            if child.is_none()
                && !history
                && let Some(peer) = self.peer_awaiting_stop_answer()
            {
                self.held_stop_notice = Some(HeldStopNotice {
                    marker,
                    generation: self.attention_generation,
                    peer: peer.to_owned(),
                    since: Instant::now(),
                    shown: false,
                });
                self.stop_marked = true;
                return;
            }
            if child.is_none() && !history {
                if self.making_way() {
                    chat::explain_stop(&mut marker, chat::CUT_SHORT_NOTICE);
                }
                self.stop_drawn = Some((marker.clone(), carrier.to_owned()));
            }
            step.events.push(Event::Item(marker));
            match child {
                // A subagent's own stop is drawn in its transcript.
                Some(parent) => route_subagent_events(&mut step.events, event_start, parent),
                None if !history => self.stop_marked = true,
                None => {}
            }
            return;
        }
        // Claude Code answers each call of a parallel batch in a message of
        // its own, so the refusals a stop leaves span the results that run
        // up to its record; anything else in between, in the same
        // conversation, means they were not. A subagent's frames interleave
        // with the lead's and say nothing of its refusals.
        if track_refusals
            && (role == Role::Assistant
                || !frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        blocks
                            .iter()
                            .all(|block| string(block, "type") == "tool_result")
                    }))
        {
            self.refused_calls
                .retain(|key| key.parent.as_deref() != child);
        }
        let fresh_assistant_output = fresh_live_carrier
            && role == Role::Assistant
            && frame["error"].is_null()
            && frame["isMeta"].as_bool() != Some(true)
            && (frame["message"]["content"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
                || frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| match string(block, "type") {
                            "text" => !string(block, "text").trim().is_empty(),
                            "thinking" => !string(block, "thinking").trim().is_empty(),
                            "redacted_thinking" => !string(block, "data").trim().is_empty(),
                            "tool_use" | "server_tool_use" => {
                                !string(block, "id").trim().is_empty()
                                    && !string(block, "name").trim().is_empty()
                            }
                            "tool_result" => !string(block, "tool_use_id").trim().is_empty(),
                            "image" => match string(&block["source"], "type") {
                                "url" => !string(&block["source"], "url").trim().is_empty(),
                                "base64" => {
                                    matches!(
                                        string(&block["source"], "media_type"),
                                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                                    ) && !string(&block["source"], "data").trim().is_empty()
                                }
                                _ => false,
                            },
                            "document" => ["data", "url", "text"]
                                .iter()
                                .any(|field| !string(&block["source"], field).trim().is_empty()),
                            _ => false,
                        })
                    }));
        if let Some(parent) = child
            && fresh_assistant_output
        {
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
        if child.is_none() && fresh_assistant_output && frame["isSynthetic"] != true {
            // A request sent again without streaming answers with no start.
            self.discard_abandoned(step);
        }
        if child.is_none()
            && fresh_assistant_output
            && frame["isSynthetic"] != true
            && let Some(id) = frame["message"]["id"].as_str().filter(|id| !id.is_empty())
            // The saved transcript already identified this root message
            // before the live connection saw the completed carrier.
            && self.pending_tail_base(id).is_none()
        {
            // A provider may deliver a complete answer without partial events.
            let was_busy = self.activity.is_busy();
            self.confirm_root_message(frame, id, step);
            if !was_busy && self.activity.is_busy() {
                self.status(true, WORKING, step);
            }
        }
        let notification = matches!(
            content,
            MessageContent::Visible {
                content: VisibleContent::Deliveries(_),
                ..
            }
        )
        .then(|| recorded_notification(frame))
        .flatten();
        let heads = notification
            .as_deref()
            .map(notification_heads)
            .unwrap_or_default();
        if let MessageContent::Visible {
            content: VisibleContent::Deliveries(delivered),
            ..
        } = &mut content
        {
            for (delivery, head) in delivered.iter_mut().zip(&heads) {
                self.command_delivery(
                    delivery,
                    &notification_field(head, "tool-use-id").unwrap_or_default(),
                    &notification_field(head, "status").unwrap_or_default(),
                    &notification_field(head, "summary").unwrap_or_default(),
                );
            }
        }
        if fresh_live_carrier && role == Role::User && child.is_none() && !model_only(frame) {
            self.settle_live_notifications(frame, step);
        }
        let (content, context) = match content {
            MessageContent::Hidden => {
                self.track_carrier(carrier, Vec::new(), child);
                return;
            }
            MessageContent::Skill { directory, body } => {
                self.skill_loaded(frame, child, directory, body, step);
                if let Some(parent) = child {
                    route_subagent_events(&mut step.events, event_start, parent);
                }
                self.track_carrier(carrier, Vec::new(), child);
                return;
            }
            MessageContent::Visible { content, context } => (content, context),
            MessageContent::Stop => unreachable!(),
        };
        // The transcript names its compaction summary; the wire folds that
        // flag away, so there the summary is the context that follows a
        // compaction boundary.
        let compaction = context
            && (frame["isCompactSummary"].as_bool() == Some(true)
                || (!history
                    && child.is_none()
                    && self.compaction_summary_due
                    && !from_another(frame)));
        if !history && child.is_none() {
            self.compaction_summary_due = false;
        }
        let context_item = if compaction {
            compaction_item
        } else {
            context_item
        };
        let content_role = if context { Role::System } else { role };
        let message = &frame["message"];
        let id = message["id"].as_str().unwrap_or(carrier);
        if let VisibleContent::Deliveries(delivered) = content {
            if !history && child.is_none() && fresh_live_carrier && frame["isReplay"] != true {
                if self.queued_turn_reserved {
                    self.start_turn(step);
                    self.status(true, WORKING, step);
                    self.autonomous_turn = true;
                } else if self.async_input
                    && self.turn_prompt.is_some()
                    && (!self.turn_prompt_received || self.turn_prompt_queued)
                {
                    self.autonomous_turn = true;
                }
            }
            if string(&frame["origin"], "kind") == "peer"
                && let Some(source) = queued_peer_source(frame)
            {
                self.remember_delivered_peer_source(source, carrier);
            }
            let replay = !history
                && child.is_none()
                && frame["isReplay"] == true
                && string(&frame["origin"], "kind") == "task-notification";
            for (index, mut content) in delivered.into_iter().enumerate() {
                let item_id = format!("{id}:{index}");
                if replay
                    && let Some(head) = heads.get(index)
                    && let ItemContent::Delivery { sender, .. } = &content
                    && !sender.is_empty()
                    && matches!(notification_tasks(head).as_slice(), [task] if task == sender)
                    && let Some(status) = task_notice(head).and_then(TaskNotice::report_status)
                {
                    let show = if status == ToolStatus::Waiting && !fresh_live_carrier {
                        // A paired-off replay must stay hidden if Claude
                        // sends its carrier again.
                        self.carrier_items
                            .get(carrier)
                            .is_none_or(|items| items.contains(&item_id))
                    } else {
                        self.show_task_ending(
                            sender,
                            status,
                            string(&frame["origin"], "runId"),
                            &notification_field(head, "tool-use-id").unwrap_or_default(),
                            TaskNotificationSource::Replay,
                            fresh_live_carrier,
                        )
                    };
                    if !show {
                        continue;
                    }
                }
                self.deduplicate(&mut content);
                step.events.push(Event::Item(Item {
                    id: item_id,
                    role,
                    content,
                    started_at: None,
                    at: None,
                }));
            }
        } else if let VisibleContent::Text(content) = content
            && !context
            && role == Role::User
            && let Some(items) = terminal_command(format!("{id}:0"), &frame["origin"], content)
        {
            step.events.extend(items.into_iter().map(Event::Item));
        } else if let VisibleContent::Text(content) = content {
            let local = (!context && role == Role::User)
                .then(|| local_command_output(content))
                .flatten();
            // A command that printed nothing, such as `/clear`, leaves no note.
            let item = if local.as_deref() == Some("") {
                None
            } else if context {
                Some(context_item(format!("{id}:0"), content.into()))
            } else if let Some(output) = local {
                Some(text_item(format!("{id}:0"), Role::System, output, false))
            } else {
                Some(text_item(
                    format!("{id}:0"),
                    role,
                    if role == Role::User {
                        slash_command_prompt(content).unwrap_or_else(|| content.into())
                    } else {
                        content.into()
                    },
                    false,
                ))
            };
            step.events.extend(item.map(Event::Item));
        } else if let VisibleContent::Blocks {
            values: content,
            tools,
        } = content
        {
            let message_key = ScopedId::new(child, id);
            let recovered_base = self.recovered_tail_base(carrier);
            let base = frame["_cagents_block_base"]
                .as_u64()
                .map(|v| v as usize)
                .or(recovered_base)
                .or_else(|| self.carrier_offsets.get(carrier).copied())
                .unwrap_or_else(|| {
                    let pending = (!history && child.is_none())
                        .then(|| self.pending_tail_base(id))
                        .flatten();
                    pending
                        .max(self.message_offsets.get(&message_key).copied())
                        .unwrap_or(0)
                });
            // Carrier offsets age out with `carrier_order`. A message's carriers
            // arrive together, so evicting the message first seen longest ago
            // leaves any message still arriving with its offset.
            if !self.carrier_offsets.contains_key(carrier) {
                self.carrier_offsets.insert(carrier.into(), base);
                let mut end = base + content.len();
                if (indexed.is_some() || recovered_base.is_some())
                    && let Some(current) = self.message_offsets.get(&message_key)
                {
                    end = end.max(*current);
                }
                if self
                    .message_offsets
                    .insert(message_key.clone(), end)
                    .is_none()
                {
                    self.message_order.push_back(message_key.clone());
                }
                while self.message_order.len() > 2048 {
                    if let Some(old) = self.message_order.pop_front() {
                        self.message_offsets.remove(&old);
                    }
                }
            }
            let mut synthetic = std::collections::HashSet::new();
            let mut references = std::collections::HashMap::new();
            let mut unverified = std::collections::HashMap::new();
            if role == Role::User {
                for (index, pair) in content.windows(2).enumerate() {
                    let marker = string(&pair[0], "text");
                    // A stored image too large to go inline went by its path.
                    let source = match string(&pair[1], "type") {
                        "image" => match image_content(&pair[1]) {
                            ItemContent::Image { path, .. } => Some(path),
                            _ => None,
                        },
                        "text" => super::super::file_references::path(string(&pair[1], "text")),
                        _ => None,
                    };
                    if string(&pair[0], "type") == "text"
                        && let Some(path) = source
                        && super::super::image_references::claims(marker, &path)
                    {
                        if let Some(reference) =
                            super::super::image_references::restore(marker, &path)
                        {
                            synthetic.insert(index);
                            references.insert(index + 1, reference);
                        } else if !path.starts_with("data:image/") {
                            // A structured owned-image claim cannot authorize
                            // a coincident local path after receipt failure.
                            // Self-contained actual inline pixels remain safe.
                            unverified.insert(
                                index + 1,
                                super::super::image_references::unverified(marker, &path),
                            );
                        }
                    }
                }
            }
            let mut tools = tools.into_iter();
            for (index, block) in content.iter().enumerate() {
                if synthetic.contains(&index) {
                    continue;
                }
                let reference = references.get(&index).cloned();
                let unavailable = unverified.get(&index);
                let stopped = indexed.is_some_and(|record| record.stopped_tools.contains(&index));
                let position = index;
                let index = self
                    .streams
                    .items(child.unwrap_or(""), id)
                    .filter(|(index, item)| {
                        *index >= base as u64
                            && match (&item.content, string(block, "type")) {
                                (
                                    ItemContent::Text {
                                        text,
                                        thinking: false,
                                        ..
                                    },
                                    "text",
                                ) => text == string(block, "text"),
                                (
                                    ItemContent::Text {
                                        text,
                                        thinking: true,
                                        ..
                                    },
                                    "thinking",
                                ) => text == string(block, "thinking"),
                                (
                                    ItemContent::Command { .. }
                                    | ItemContent::Changes { .. }
                                    | ItemContent::WebSearch { .. }
                                    | ItemContent::Tool { .. },
                                    "tool_use" | "server_tool_use",
                                ) => item.id == string(block, "id"),
                                _ => false,
                            }
                    })
                    .map(|(index, _)| index as usize)
                    .min()
                    .unwrap_or(base + index);
                let block_type = string(block, "type");
                match block_type {
                    "" => self.warn_unknown("content", "<untyped>"),
                    "text" | "thinking" | "redacted_thinking" => {
                        self.streams
                            .carried(child.unwrap_or(""), &format!("{id}:{index}"));
                        let text = match block_type {
                            "redacted_thinking" => "[Redacted thinking]",
                            "thinking" => string(block, "thinking"),
                            _ => string(block, "text"),
                        };
                        // Prose between tool calls that the server sends as a
                        // thinking block. A streamed block started out as
                        // thinking; this item, under the same id, replaces it.
                        let narration = role == Role::Assistant
                            && !context
                            && narration::is_narration(frame, position, block);
                        let thinking = block_type != "text" && !narration;
                        // A reader's prompt from another Claude client can
                        // carry the client's notes to the model as blocks
                        // of their own, and a fork's first turn its setup.
                        if !context && !thinking && role == Role::User && model_only_note(text) {
                            continue;
                        }
                        // A file handed over by its path is the attachment
                        // the reader sent, not words they wrote.
                        if !context
                            && block_type == "text"
                            && role == Role::User
                            && let Some(path) = super::super::file_references::path(text)
                        {
                            let path = if unavailable.is_some() {
                                String::new()
                            } else {
                                path
                            };
                            let mut item = super::super::file_references::item(
                                format!("{id}:{index}"),
                                path,
                                reference,
                            );
                            if let (Some(reason), ItemContent::Image { description, .. }) =
                                (unavailable, &mut item.content)
                            {
                                description.clone_from(reason);
                            }
                            step.events.push(Event::Item(item));
                            continue;
                        }
                        if !context
                            && !thinking
                            && role == Role::User
                            && let Some(items) =
                                terminal_command(format!("{id}:{index}"), &frame["origin"], text)
                        {
                            step.events.extend(items.into_iter().map(Event::Item));
                            continue;
                        }
                        let local = (!context && !thinking && role == Role::User)
                            .then(|| local_command_output(text))
                            .flatten();
                        if local.as_deref() == Some("") {
                            continue;
                        }
                        step.events.push(Event::Item(if context {
                            context_item(format!("{id}:{index}"), text.into())
                        } else if let Some(output) = local {
                            text_item(format!("{id}:{index}"), Role::System, output, false)
                        } else if narration {
                            commentary_item(format!("{id}:{index}"), text.into())
                        } else {
                            text_item(format!("{id}:{index}"), role, text.into(), thinking)
                        }));
                    }
                    "tool_use" | "server_tool_use" => {
                        let Some(PreparedTool::Call { id: tool_id, call }) = tools.next() else {
                            unreachable!("tool calls are prepared in content order")
                        };
                        let tool_id = tool_id.to_owned();
                        let PreparedToolCall {
                            name,
                            input,
                            cache_input,
                        } = call;
                        // The call is whole now, however its stream ends.
                        self.streams.carried(child.unwrap_or(""), &tool_id);
                        // A replayed command ran in an earlier process's
                        // shell, but a worktree entered may last beyond it.
                        let lasts = !history || matches!(name, "EnterWorktree" | "ExitWorktree");
                        if lasts && child.is_none_or(str::is_empty) {
                            self.shell_place.saw(&tool_id, name, input, &self.cwd);
                        }
                        let item = Item {
                            id: tool_id.clone(),
                            role: Role::Assistant,
                            content: tool_content(name, input, &self.cwd),
                            started_at: None,
                            at: None,
                        };
                        // A replayed background command whose acknowledgement
                        // the history lacks still ended as its recorded
                        // notification says; the acknowledgement, when it
                        // follows, settles it the same way.
                        let mut item = item;
                        if history
                            && block["input"]["run_in_background"].as_bool() == Some(true)
                            && matches!(item.content, ItemContent::Command { .. })
                            && let Some(outcome) = self.history_outcomes.get(&tool_id)
                        {
                            outcome.settle(&mut item.content);
                        }
                        if let Some(status @ ToolStatus::Running) = item.content.status_mut() {
                            if indexed.is_some_and(|record| {
                                record.unavailable_results.contains(&position)
                            }) {
                                *status = ToolStatus::Ended;
                            } else if stopped {
                                *status = ToolStatus::Stopped;
                            }
                        }
                        // Replayed assistant envelopes must not reset a completed tool result.
                        if !Self::completed_tool(&self.tools, child, &item.id) {
                            if cache_input {
                                self.remember_tool_input(child, &tool_id, input);
                            }
                            let agent = matches!(&item.content, ItemContent::Tool { name, .. } if name == "Agent");
                            if agent {
                                global_task_removals
                                    .extend(self.task_rows_for_agent(child, &tool_id));
                                let ended = child
                                    .is_none()
                                    .then(|| self.ended_agent(&tool_id))
                                    .flatten();
                                let background = child.is_none().then(|| {
                                    block["input"]["run_in_background"].as_bool() == Some(true)
                                });
                                if background == Some(true) && ended.is_none() {
                                    self.background_agents.insert(tool_id.clone());
                                }
                                let input = &block["input"];
                                let model = block["input"]["model"].as_str().map(str::to_owned);
                                let kind = agent_label(
                                    string(input, "name"),
                                    string(input, "description"),
                                    string(input, "subagent_type"),
                                );
                                if !kind.is_empty() {
                                    self.labelled_agents.insert(tool_id.clone());
                                }
                                if child.is_none() {
                                    self.record_agent_profile(
                                        &tool_id,
                                        AgentLabel::of(input),
                                        model.clone(),
                                    );
                                }
                                step.events.push(Event::Subagent {
                                    model,
                                    waiting: None,
                                    detail: None,
                                    id: tool_id.clone(),
                                    kind: kind.into(),
                                    description: string(&block["input"], "description").into(),
                                    status: ended.or_else(|| item.content.status()),
                                    background,
                                });
                            }
                            if matches!(item.content, ItemContent::Changes { .. }) {
                                self.edit_tools
                                    .insert(ScopedId::new(child, &tool_id), name.into());
                            }
                            // The conversation's own to-do list is its plan;
                            // a subagent's is its own and not the
                            // conversation's. Its result says whether the
                            // call changed it.
                            if child.is_none()
                                && let Some(call) = PlanCall::of(name, input)
                            {
                                if self.plan_calls.len() >= MAX_TOOLS {
                                    self.plan_calls.clear();
                                }
                                self.plan_calls.insert(tool_id.clone(), call);
                            }
                            if name == "Skill" {
                                let call = ScopedId::new(child, &tool_id);
                                if self.loaded_skills.contains(&call) {
                                    // A repeated call keeps what it loaded.
                                    let Some(ItemContent::Tool { output: loaded, .. }) =
                                        self.tool_item(&call).map(|known| known.content)
                                    else {
                                        // The instructions are already in the transcript.
                                        if let Some(status) =
                                            self.tools.get(&call).and_then(|tool| tool.status)
                                        {
                                            step.events.push(call.settlement(status, None, None));
                                        }
                                        continue;
                                    };
                                    if let ItemContent::Tool { output, .. } = &mut item.content {
                                        *output = loaded;
                                    }
                                } else {
                                    self.skill_loads.retain(|(known, _)| known != &call);
                                    self.skill_loads
                                        .push_back((call, string(&block["input"], "skill").into()));
                                    while self.skill_loads.len() > MAX_SKILL_LOADS {
                                        self.skill_loads.pop_front();
                                    }
                                }
                            }
                            self.tool(child, &item);
                            if child.is_none()
                                && agent
                                && item.content.status() == Some(ToolStatus::Running)
                            {
                                retired_agents.extend(self.retain_agent_call(&tool_id));
                            }
                            step.events.push(Event::Item(item));
                        } else if history {
                            // Keep the original call position as an overlap
                            // anchor without changing its confirmed outcome.
                            if let Some(completed) = self.tool_item(&ScopedId::new(child, &tool_id))
                            {
                                step.events.push(Event::Item(completed));
                            }
                        }
                    }
                    "tool_result" => {
                        let Some(PreparedTool::Result { id: tool_id, call }) = tools.next() else {
                            unreachable!("tool results are prepared in content order")
                        };
                        let tool_id = tool_id.to_owned();
                        let key = ScopedId::new(child, &tool_id);
                        let previous = self.tool_item(&key);
                        let failed = block["is_error"].as_bool() == Some(true);
                        // The structured result is the frame's, so it is
                        // this block's only when the frame has no other.
                        let structured = if content.len() == 1 {
                            structured_result(frame)
                        } else {
                            &Value::Null
                        };
                        // A call that changed the conversation's plan
                        // publishes it once it succeeds; a refused or
                        // failed one changed nothing.
                        if child.is_none() {
                            let plan_call = self.plan_calls.remove(&tool_id).or_else(|| {
                                call.as_ref()
                                    .and_then(|call| PlanCall::of(call.name, call.input))
                            });
                            if let Some(plan_call) = plan_call.filter(|_| !failed)
                                && let Some(steps) = self.plan_tasks.apply(
                                    plan_call,
                                    structured,
                                    &content_text(&block["content"]),
                                )
                            {
                                step.events.push(Event::Plan { steps });
                            }
                        }
                        let kind = self.tools.get(&key).map(|tool| tool.kind);
                        let needs_call = previous.is_none() || kind == Some(ToolKind::Placeholder);
                        let recovered = if needs_call {
                            if let Some(PreparedToolCall {
                                name,
                                input,
                                cache_input,
                            }) = call
                            {
                                if cache_input {
                                    self.remember_tool_input(child, &tool_id, input);
                                }
                                let content = tool_content(name, input, &self.cwd);
                                if matches!(&content, ItemContent::Changes { .. }) {
                                    self.edit_tools
                                        .insert(ScopedId::new(child, &tool_id), name.into());
                                }
                                Some(content)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let keep_instructions =
                            previous.is_none() && !failed && self.loaded_skills.contains(&key);
                        let patch_only = keep_instructions
                            || (previous.is_none() && recovered.is_none() && kind.is_some());
                        let recovered = recovered.map(|content| Item {
                            id: tool_id.clone(),
                            role: Role::Assistant,
                            content,
                            started_at: None,
                            at: None,
                        });
                        let pre_clear_agent = !history
                            && child.is_none()
                            && kind.is_none()
                            && recovered.is_none()
                            && (self.known_direct_agent(&tool_id) || async_launch(frame));
                        let mut item = recovered.or(previous).unwrap_or_else(|| {
                            let content = match kind {
                                Some(ToolKind::Command(action)) => {
                                    let command = if action == CommandAction::Read {
                                        self.tool_inputs
                                            .get(&key)
                                            .and_then(|input| {
                                                serde_json::from_str::<Value>(input).ok()
                                            })
                                            .map(|input| string(&input, "file_path").to_owned())
                                            .unwrap_or_default()
                                    } else {
                                        String::new()
                                    };
                                    // With no directory it would read as still being written.
                                    command_content(
                                        String::new(),
                                        command,
                                        self.cwd.to_string_lossy().into_owned(),
                                        action,
                                    )
                                }
                                Some(ToolKind::Changes) => ItemContent::Changes {
                                    changes: Vec::new(),
                                    status: ToolStatus::Running,
                                },
                                kind => ItemContent::Tool {
                                    name: match kind {
                                        Some(ToolKind::Agent) => "Agent",
                                        _ if pre_clear_agent => "Agent",
                                        Some(ToolKind::SendMessage) => "SendMessage",
                                        _ => "Tool",
                                    }
                                    .into(),
                                    input: String::new(),
                                    output: String::new(),
                                    status: ToolStatus::Running,
                                },
                            };
                            Item {
                                id: tool_id.clone(),
                                role: Role::Assistant,
                                content,
                                started_at: None,
                                at: None,
                            }
                        });
                        // A skill's instructions can arrive before the
                        // result that only says it is launching.
                        let instructions = self
                            .loaded_skills
                            .contains(&ScopedId::new(child, &tool_id))
                            .then(|| match &item.content {
                                ItemContent::Tool { output, .. } => output.clone(),
                                _ => String::new(),
                            });
                        let text = self
                            .saved_outputs
                            .take(carrier, string(block, "tool_use_id"))
                            .unwrap_or_else(|| content_text(&block["content"]));
                        let proposed = matches!(
                            &item.content,
                            ItemContent::Tool { name, .. } if name == plan::TOOL
                        )
                        .then(|| text.clone());
                        // A plan already settled keeps its answer when its
                        // result is read again, after what this session
                        // asked may be forgotten.
                        let answered = proposed
                            .is_some()
                            .then(|| plan::answered(&item.content))
                            .flatten();
                        // Claude Code's permission check blocked the call,
                        // by its advisory or by its result's wording. A stop
                        // is worded as the person declining a call, never as
                        // the check blocking it.
                        let blocked = self.blocked_calls.contains(&key)
                            || self.history_blocked_calls.contains(&key)
                            || blocked_by_permissions(&text);
                        apply_result(
                            &mut item.content,
                            text,
                            failed,
                            blocked,
                            self.edit_tools
                                .get(&ScopedId::new(child, &tool_id))
                                .map(String::as_str),
                            self.tool_inputs
                                .get(&ScopedId::new(child, &tool_id))
                                .map(String::as_str),
                            structured,
                        );
                        if stopped
                            && let Some(status @ ToolStatus::Denied) = item.content.status_mut()
                        {
                            *status = ToolStatus::Stopped;
                        }
                        plan::entered(&mut item.content, structured);
                        if let Some(text) = proposed {
                            plan::settle(
                                &mut item.content,
                                &text,
                                structured,
                                self.proposals.iter().find(|known| known.call == tool_id),
                            );
                        }
                        if let Some(answered) = answered {
                            item.content = answered;
                        }
                        if let (
                            Some(instructions),
                            ItemContent::Tool {
                                output,
                                status: ToolStatus::Succeeded,
                                ..
                            },
                        ) = (instructions, &mut item.content)
                        {
                            *output = instructions;
                        }
                        // Instructions follow the result of the skill that
                        // just launched, and a skill that did not launch
                        // loads nothing.
                        let call = ScopedId::new(child, &tool_id);
                        if let Some(index) = self
                            .skill_loads
                            .iter()
                            .position(|(known, _)| *known == call)
                            && let Some(load) = self.skill_loads.remove(index)
                            && matches!(
                                item.content.status(),
                                Some(ToolStatus::Running | ToolStatus::Succeeded)
                            )
                        {
                            self.skill_loads.push_back(load);
                        }
                        let background_settled =
                            if let Some(task) = structured["backgroundTaskId"].as_str() {
                                self.left_foreground(task);
                                let settled =
                                    self.background_launch(&tool_id, history, &mut item.content);
                                if item.content.status() == Some(ToolStatus::Running) {
                                    self.launched(ScopedId::new(child, &tool_id));
                                    self.command_task_call(task, &tool_id);
                                }
                                settled
                            } else {
                                false
                            };
                        if matches!(&item.content, ItemContent::Tool { name, .. } if name == "Agent")
                        {
                            // A nested agent's progress never reaches this
                            // conversation, so only its launch is known.
                            let launched = child.is_none() && async_launch(frame);
                            let ended = self.ended_agent(&tool_id);
                            let superseded = child.is_none() && self.is_superseded(&tool_id);
                            let was_background = self.background_agents.contains(&tool_id);
                            if launched && ended.is_none() && !superseded {
                                self.background_agents.insert(tool_id.clone());
                            }
                            let background = self.background_agents.contains(&tool_id);
                            let status = if let Some(ended) =
                                ended.filter(|ended| launched || *ended == ToolStatus::Stopped)
                            {
                                ended
                            } else if background
                                && item.content.status() == Some(ToolStatus::Succeeded)
                            {
                                ToolStatus::Running
                            } else {
                                item.content.status().unwrap_or(ToolStatus::Running)
                            };
                            // Claude Code refused the call, as it does one
                            // past its limit of agents at once: a launch that
                            // failed with nothing from its agent started none.
                            // A transcript says so by other means; see
                            // [`History::refused_launches`].
                            let refused = !history
                                && child.is_none()
                                && !launched
                                && ended.is_none()
                                && matches!(status, ToolStatus::Failed | ToolStatus::Denied)
                                && matches!(&item.content, ItemContent::Tool { output, .. }
                                    if agent_address(structured, output).is_none())
                                && !self.agent_started(&tool_id);
                            if child.is_none() && status != ToolStatus::Running {
                                self.background_agents.remove(&tool_id);
                                if was_background
                                    && status != ToolStatus::Waiting
                                    && self.ended_agent(&tool_id) != Some(ToolStatus::Stopped)
                                {
                                    self.ended_agents.retain(|(known, _)| known != &tool_id);
                                    self.ended_agents.push_back((tool_id.clone(), status));
                                    if self.ended_agents.len() > MAX_TOOLS {
                                        self.ended_agents.pop_front();
                                    }
                                }
                            }
                            // Do not fabricate a phantom Subagent row in a
                            // cleared conversation for an agent that already
                            // ended or was superseded before the reset.
                            let show_subagent = child.is_some()
                                || (!superseded
                                    && (self.represented_agent(&tool_id)
                                        || (ended.is_none() && (!pre_clear_agent || launched))));
                            if refused {
                                self.refused_agents.insert(tool_id.clone());
                                self.set_represented_status(&tool_id, status);
                                step.events.push(Event::SubagentRetired {
                                    id: tool_id.clone(),
                                });
                            } else if show_subagent {
                                let (sub_kind, sub_description, sub_model) = if child.is_none()
                                    && !self.represented_agent(&tool_id)
                                {
                                    let profile = self
                                        .agent_profiles
                                        .get(&tool_id)
                                        .cloned()
                                        .unwrap_or_default();
                                    if !profile.label.kind.is_empty() {
                                        self.labelled_agents.insert(tool_id.clone());
                                    }
                                    self.represented_agents.set(&tool_id, status);
                                    (profile.label.kind, profile.label.description, profile.model)
                                } else {
                                    self.set_represented_status(&tool_id, status);
                                    (String::new(), String::new(), None)
                                };
                                step.events.push(Event::Subagent {
                                    model: sub_model,
                                    waiting: None,
                                    detail: (status == ToolStatus::Failed).then(|| {
                                        if let ItemContent::Tool { output, .. } = &item.content {
                                            bounded_failure_detail([output.as_str()])
                                        } else {
                                            "The agent failed without reporting a reason".into()
                                        }
                                    }),
                                    id: tool_id.clone(),
                                    kind: sub_kind,
                                    description: sub_description,
                                    status: Some(status),
                                    // Claude Code may move an agent it started in
                                    // the foreground there unasked.
                                    background: background.then_some(true),
                                });
                            }
                            if let ItemContent::Tool { output, .. } = &item.content
                                && let Some(address) = agent_address(structured, output)
                            {
                                if !history
                                    && child.is_none()
                                    && let Some(previous) = self.agent_call(&address, &tool_id)
                                {
                                    step.events.push(subagent_status(
                                        previous,
                                        ToolStatus::Ended,
                                        Some("Superseded by a later run of this agent"),
                                        false,
                                    ));
                                }
                                if self.addressed_agents.insert(tool_id.clone()) {
                                    step.events.push(Event::AgentAddress(AgentAddress {
                                        address,
                                        subagent: tool_id.clone(),
                                    }));
                                }
                            }
                        }
                        if let Some(content) = block["content"].as_array() {
                            // The picture a Read returned is the file it read,
                            // and is named for it.
                            let read = match &item.content {
                                ItemContent::Command {
                                    action: CommandAction::Read,
                                    command,
                                    ..
                                } => Path::new(command)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned()),
                                _ => None,
                            };
                            for (index, attachment) in content
                                .iter()
                                .enumerate()
                                .filter(|(_, value)| string(value, "type") == "image")
                            {
                                let mut image = image_content(attachment);
                                if let (ItemContent::Image { description, .. }, Some(name)) =
                                    (&mut image, &read)
                                {
                                    description.clone_from(name);
                                }
                                step.events.push(Event::Item(Item {
                                    id: format!("{}:image:{index}", item.id),
                                    role: Role::Assistant,
                                    content: image,
                                    started_at: None,
                                    at: None,
                                }));
                            }
                        }
                        if track_refusals
                            && !blocked
                            && item.content.status() == Some(ToolStatus::Denied)
                        {
                            self.refused_calls.push(ScopedId::new(child, &item.id));
                        }
                        if patch_only {
                            use chat::ToolSettlementDetail as Detail;
                            let status = item.content.status().unwrap_or(ToolStatus::Succeeded);
                            let exit_code = match &item.content {
                                ItemContent::Command { exit_code, .. } => *exit_code,
                                _ => None,
                            };
                            let detail = if keep_instructions || (!history && !fresh_live_carrier) {
                                None
                            } else {
                                match item.content {
                                    ItemContent::Tool { name, output, .. }
                                        if kind == Some(ToolKind::Changes) =>
                                    {
                                        Some(Detail::EditFailed {
                                            name,
                                            input: self.tool_inputs.get(&key).cloned(),
                                            output,
                                        })
                                    }
                                    ItemContent::Changes { .. } => {
                                        let (updated, diff) =
                                            super::super::claude_edits::applied_detail(structured);
                                        (updated || diff.is_some())
                                            .then_some(Detail::EditApplied { updated, diff })
                                    }
                                    ItemContent::Command { output, .. } if background_settled => {
                                        // A late acknowledgement must preserve any result
                                        // already projected, even if its summary no longer
                                        // fits in this adapter's optional cache.
                                        Some(Detail::CommandSummary(output))
                                    }
                                    ItemContent::Command { output, .. }
                                    | ItemContent::Tool { output, .. } => {
                                        Some(Detail::Output(output))
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(tool) = self.tools.get_mut(&key) {
                                tool.status = Some(status);
                                if matches!(
                                    detail,
                                    Some(Detail::EditFailed { .. } | Detail::EditApplied { .. })
                                ) {
                                    self.tool_bodies.remove(std::mem::replace(
                                        &mut tool.body,
                                        Body::Unavailable,
                                    ));
                                    if matches!(detail, Some(Detail::EditFailed { .. })) {
                                        tool.kind = ToolKind::Tool;
                                    }
                                }
                            }
                            step.events
                                .push(key.settlement_with(status, exit_code, detail));
                        } else if !pre_clear_agent {
                            self.tool(child, &item);
                            step.events.push(Event::Item(item));
                        }
                    }
                    "image" => step.events.push(Event::Item(Item {
                        id: format!("{id}:{index}"),
                        role: content_role,
                        content: match image_content(block) {
                            ItemContent::Image {
                                path, description, ..
                            } => ItemContent::Image {
                                path: if unavailable.is_some() {
                                    String::new()
                                } else {
                                    path
                                },
                                description: unavailable.cloned().unwrap_or_else(|| {
                                    reference
                                        .as_ref()
                                        .map(|reference| reference.label())
                                        .unwrap_or(description)
                                }),
                                reference,
                                steered: false,
                            },
                            content => content,
                        },
                        started_at: None,
                        at: None,
                    })),
                    // A document cagents put inline is titled with its
                    // path, so its chip opens the file like one sent by path.
                    "document" => step.events.push(Event::Item(match string(block, "title") {
                        title if title.starts_with('/') => {
                            let mut item = super::super::file_references::item(
                                format!("{id}:{index}"),
                                title.to_owned(),
                                None,
                            );
                            item.role = content_role;
                            item
                        }
                        title => Item {
                            id: format!("{id}:{index}"),
                            role: content_role,
                            content: ItemContent::Image {
                                reference: None,
                                path: String::new(),
                                description: format!("Claude document: {title}"),
                                steered: false,
                            },
                            started_at: None,
                            at: None,
                        },
                    })),
                    other => {
                        self.warn_unknown("content", other);
                        if !history && child.is_none() && role == Role::Assistant {
                            self.turn_unsupported_content = true;
                        }
                    }
                }
            }
        }
        if role == Role::Assistant {
            if !history
                && child.is_none()
                && step.events[event_start..]
                    .iter()
                    .any(|event| matches!(event, Event::Item(_)))
            {
                self.turn_visible_content = true;
            }
            if frame["error"].as_str().is_some() {
                for event in &mut step.events[event_start..] {
                    if let Event::Item(item) = event
                        && chat::failure::mark_provider_error(Provider::Claude, item)
                        && child.is_none()
                        && !history
                        && self.turn_error_items.len() < 64
                        && let Some(body) =
                            chat::failure::provider_error_text(Provider::Claude, item)
                    {
                        self.turn_error_items.push(body.to_owned());
                    }
                }
            }
            if child.is_none() && frame["context_usage"].is_object() {
                self.context_report(&frame["context_usage"]);
                step.events.push(Event::Usage(self.usage.clone()));
            }
            if let Some(error) = frame["error"].as_str() {
                let message = self.login.report(error, &content_text(&message["content"]));
                if child.is_none() {
                    self.login.said(Some(&message));
                    if !history
                        && frame["isReplay"] != true
                        && let Some(kind) = blocking_turn_failure(&message)
                    {
                        let hold_result = match kind {
                            chat::failure::FailureKind::Authentication => {
                                self.turn_sign_in_failed = true;
                                self.hold_queue_for_sign_in(step)
                            }
                            chat::failure::FailureKind::AccountLimit
                            | chat::failure::FailureKind::NoAllowance => {
                                self.hold_queue_for_usage_limit(step)
                            }
                            _ => self.hold_queue_for_reader(step),
                        };
                        if let Err(hold_error) = hold_result {
                            tracing::warn!(
                                error = %hold_error,
                                "could not cancel in-flight Claude queue on blocking assistant error"
                            );
                        }
                    }
                }
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
            if child.is_none() {
                if !history && let Some(model) = message["model"].as_str() {
                    self.observe_context_model(model, step);
                }
                self.update_usage(&message["usage"], step);
            }
        }
        let ids = step.events[event_start..]
            .iter()
            .filter_map(|event| match event {
                Event::Item(item) => Some(item.id.clone()),
                Event::ToolSettlement { parent, id, .. } if parent.as_deref() == child => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        if let Some(parent) = child {
            let fallback_kind = agent_label(
                "",
                string(frame, "task_description"),
                string(frame, "subagent_type"),
            );
            self.record_agent_profile_fallback(
                parent,
                fallback_kind,
                string(frame, "task_description"),
            );
            let (kind, description, model) = if self.labelled_agents.contains(parent) {
                (
                    String::new(),
                    string(frame, "task_description").into(),
                    None,
                )
            } else if let Some(profile) = self
                .agent_profiles
                .get(parent)
                .filter(|profile| profile.authoritative && !profile.label.kind.is_empty())
                .cloned()
            {
                self.labelled_agents.insert(parent.into());
                (
                    profile.label.kind,
                    if profile.label.description.is_empty() {
                        string(frame, "task_description").into()
                    } else {
                        profile.label.description
                    },
                    profile.model,
                )
            } else {
                (
                    fallback_kind.into(),
                    string(frame, "task_description").into(),
                    None,
                )
            };
            step.events.push(Event::Subagent {
                model,
                waiting: None,
                detail: None,
                id: parent.into(),
                // The Agent call's label, once published, outranks what a
                // child's frame may carry; an empty kind leaves it in place.
                kind,
                description,
                status: None,
                background: None,
            });
            route_subagent_events(&mut step.events, event_start, parent);
        }
        self.track_carrier(carrier, ids, child);
        // Retracting the new call must not retract the older call whose
        // slot it took. Retire both rows outside the carrier's own items.
        for call in retired_agents {
            step.events.push(subagent_status(
                call.id.clone(),
                ToolStatus::Ended,
                None,
                false,
            ));
            step.events
                .push(call.settlement(ToolStatus::Ended, None, None));
        }
        // System task rows belong to the main transcript even if the Agent
        // tool arrives in a nested transcript. Emit their removals only after
        // routing that tool's own events to its parent agent.
        if !global_task_removals.is_empty() {
            step.events.push(Event::ItemsRemoved {
                ids: global_task_removals,
            });
        }
    }
    /// Enrich a notification with the original Bash description and command,
    /// when its unambiguous tool-use identity still names that call.
    pub(super) fn command_delivery(
        &self,
        delivery: &mut ItemContent,
        tool: &str,
        status: &str,
        summary: &str,
    ) {
        let Some(key) = self.task_call(tool) else {
            return;
        };
        let Some(tool) = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key))
            .filter(|tool| tool.kind == ToolKind::Command(CommandAction::Run))
        else {
            return;
        };
        let Some(Item {
            content:
                ItemContent::Command {
                    label,
                    command,
                    action: CommandAction::Run,
                    ..
                },
            ..
        }) = tool.load(&self.tool_bodies)
        else {
            return;
        };
        let Some((heading, detail)) = command_notification(summary, status, &label, &command, true)
        else {
            return;
        };
        if let ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            summary,
            body,
            ..
        } = delivery
        {
            *summary = heading;
            *body = detail;
        }
    }
}
