use super::*;

/// What Claude reads for a plan whose changes came with files, which only a
/// message can carry.
pub(super) const REVISION_FOLLOWS: &str =
    "What to change is in the message sent with this answer, along with its attachments.";

/// How a `PromptMode::Queue` or courier prompt is routed through `submit_prompt_inner`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptRoute {
    /// Ordinary prompt: `Send` and `Steer` write to stdin; `Queue` buffers locally.
    Standard,
    /// Courier steer: written to stdin without joining the reader's visible queue.
    Courier,
    /// Buffered `Queue` flushed to stdin (`"priority": "later"`) for `SendQueuedNow`.
    WireQueue,
}

impl Claude {
    pub(super) fn tool(&mut self, parent: Option<&str>, item: &Item) {
        let key = ScopedId::new(parent, &item.id);
        let previous = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key));
        let saved = Tool::save(&mut self.tool_bodies, item, previous);
        if let Some(old) = self.tools.insert(key.clone(), saved) {
            self.tool_bodies.remove(old.body);
        } else {
            self.tool_order.push_back(key.clone());
        }
        self.forget_evicted_launch(&key);
        while self.tool_order.len() > MAX_TOOLS {
            let key = self.tool_order.pop_front().unwrap();
            self.forget_tool_metadata(&key);
            if let Some(tool) = self.tools.remove(&key) {
                if self.launches.contains(&key) {
                    self.evicted_launches.insert(key.clone(), tool);
                } else {
                    self.tool_bodies.remove(tool.body);
                }
            }
        }
    }

    /// Move a direct agent out of ordinary tool eviction. Return the call
    /// whose result we can no longer recognize if every slot was in use.
    pub(super) fn retain_agent_call(&mut self, id: &str) -> Option<ScopedId> {
        let key = ScopedId::new(None, id);
        // The stream may have cached the call before its assistant envelope.
        let index = self.tool_order.iter().position(|known| known == &key)?;
        self.tool_order.remove(index);
        self.agent_order.push_back(key);
        if self.agent_order.len() <= MAX_TOOLS {
            return None;
        }
        let settled = self
            .agent_order
            .iter()
            .position(|key| !self.tools[key].status.is_some_and(ToolStatus::is_live));
        let oldest = self.agent_order.remove(settled.unwrap_or(0)).unwrap();
        self.forget_tool(&oldest);
        settled.is_none().then_some(oldest)
    }

    pub(super) fn tool_item(&self, key: &ScopedId) -> Option<Item> {
        self.tools
            .get(key)
            .and_then(|tool| tool.load(&self.tool_bodies))
    }

    /// Remember a background command that is running until its task's
    /// notification arrives.
    pub(super) fn launched(&mut self, key: ScopedId) {
        self.launches.retain(|known| known != &key);
        self.launches.push_back(key);
        if self.launches.len() > MAX_TOOLS
            && let Some(oldest) = self.launches.pop_front()
        {
            self.forget_evicted_launch(&oldest);
        }
    }
    pub(super) fn forget_evicted_launch(&mut self, key: &ScopedId) {
        if let Some(tool) = self.evicted_launches.remove(key) {
            self.tool_bodies.remove(tool.body);
        }
    }
    pub(super) fn forget_tool(&mut self, key: &ScopedId) {
        if let Some(tool) = self.tools.remove(key) {
            self.tool_order.retain(|known| known != key);
            self.agent_order.retain(|known| known != key);
            self.tool_bodies.remove(tool.body);
        }
        self.launches.retain(|known| known != key);
        self.forget_evicted_launch(key);
        self.forget_tool_metadata(key);
    }
    pub(super) fn forget_tool_metadata(&mut self, key: &ScopedId) {
        self.labelled_agents.remove(&key.id);
        self.edit_tools.remove(key);
        self.loaded_skills.remove(key);
        self.skill_loads.retain(|(known, _)| known != key);
        self.tool_inputs.remove(key);
        self.tool_input_order.retain(|known| known != key);
        if key.parent.is_none() {
            self.visible_task_rows.remove(&key.id);
        }
    }
    /// Shows the instructions a skill loaded as its call's output, so that
    /// loading it is one "Read skill" step, its text read on demand. The
    /// transcript names the call; the wire names only the skill's directory,
    /// which is the skill the latest call in that conversation asked for.
    /// Instructions no call asked for were expanded from a command the
    /// reader typed, which their prompt already shows.
    pub(super) fn skill_loaded(
        &mut self,
        frame: &Value,
        child: Option<&str>,
        directory: &str,
        body: String,
        step: &mut Step,
    ) {
        let call = match frame["sourceToolUseID"].as_str() {
            // The main chat's saved instructions load only into the call
            // their page found on their own branch; another branch's call may
            // share its ID. A helper's are replayed in order with its calls.
            Some(_) if child.is_none() && frame[SKILL_CALL].is_null() => return,
            Some(id) => ScopedId::new(child, id),
            None => {
                let scope = ScopedId::new(child, "").parent;
                let named = |skill: &str| {
                    skill == directory
                        || skill
                            .rsplit_once(':')
                            .is_some_and(|(_, name)| name == directory)
                };
                // The latest launch of the skill it names, or, when the
                // skill's name is not its directory's, the one skill this
                // agent is loading.
                let mut pending = self
                    .skill_loads
                    .iter()
                    .rev()
                    .filter(|(call, _)| call.parent == scope);
                let named_call = pending.clone().find(|(_, skill)| named(skill));
                match named_call.or_else(|| {
                    let only = pending.next();
                    pending.next().is_none().then_some(only).flatten()
                }) {
                    Some((call, _)) => call.clone(),
                    None => return,
                }
            }
        };
        self.skill_loads.retain(|(known, _)| known != &call);
        // A reopened chat's page carries the call when the call and its
        // result are on an earlier page; the call launched, as its
        // instructions loaded.
        let saved = &frame[SKILL_CALL];
        let Some(mut item) = self.tool_item(&call).or_else(|| {
            (string(saved, "name") == "Skill").then(|| {
                let mut content = tool_content("Skill", &saved["input"], &self.cwd);
                if let ItemContent::Tool { status, .. } = &mut content {
                    *status = ToolStatus::Succeeded;
                }
                Item {
                    id: call.id.clone(),
                    role: Role::Assistant,
                    content,
                    started_at: None,
                    at: None,
                }
            })
        }) else {
            // The live call was already published. Update its stored output
            // even when the adapter could not keep a copy of the call.
            if let Some(tool) = self
                .tools
                .get_mut(&call)
                .filter(|tool| tool.kind == ToolKind::Skill)
                && let Some(status) = tool.status
            {
                // A failed spill read can recover, but its body predates the
                // instructions and must never replace the transcript output.
                let stale = std::mem::replace(&mut tool.body, Body::Unavailable);
                self.tool_bodies.remove(stale);
                self.loaded_skills.insert(call.clone());
                step.events.push(call.settlement(status, None, Some(body)));
            }
            return;
        };
        let ItemContent::Tool { name, output, .. } = &mut item.content else {
            return;
        };
        if name != "Skill" {
            return;
        }
        *output = body;
        self.loaded_skills.insert(call);
        self.tool(child, &item);
        step.events.push(Event::Item(item));
    }
    pub(super) fn completed_tool(
        tools: &HashMap<ScopedId, Tool>,
        parent: Option<&str>,
        id: &str,
    ) -> bool {
        tools
            .get(&ScopedId::new(parent, id))
            .and_then(|old| old.status)
            .is_some_and(|status| status != ToolStatus::Running)
    }
    pub(super) fn task_rows_for_agent(&mut self, parent: Option<&str>, tool: &str) -> Vec<String> {
        let incoming = ScopedId::new(parent, tool);
        if self
            .tools
            .keys()
            .any(|known| known.id == tool && known.parent != incoming.parent)
        {
            // Task notifications carry no transcript. Keep their fallback row
            // while more than one scope could own the reported tool ID.
            return Vec::new();
        }
        self.agent_task_calls
            .iter()
            .filter(|(known, _)| known == tool)
            .map(|(_, task)| format!("claude-task:{task}"))
            .filter(|id| self.visible_task_rows.remove(id))
            .collect()
    }
    pub(super) fn remember_tool_input(&mut self, parent: Option<&str>, id: &str, input: &Value) {
        let key = ScopedId::new(parent, id);
        if !self.tool_inputs.contains_key(&key) {
            self.tool_input_order.push_back(key.clone());
        }
        self.tool_inputs.insert(key, input.to_string());
        while self.tool_input_order.len() > chat::PermissionDenial::LIMIT {
            if let Some(expired) = self.tool_input_order.pop_front() {
                self.tool_inputs.remove(&expired);
            }
        }
    }
    pub(super) fn send_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
    ) -> Result<Step, String> {
        self.submit_prompt(text, attachments, mode, false, None)
    }
    /// Starts the turn of a prompt cagents kept on schedule, under an ID
    /// that says so wherever Claude Code echoes or saves it.
    pub(super) fn run_scheduled(&mut self, prompt: String, wakeup: bool) -> Result<Step, String> {
        if !self.owned_schedule {
            return Err(chat::SCHEDULE_UNOWNED.into());
        }
        let fired = if wakeup {
            chat::schedule::Fired::Wakeup
        } else {
            chat::schedule::Fired::Job
        };
        self.submit_prompt(
            prompt,
            Vec::new(),
            PromptMode::Send,
            false,
            Some(fired.new_id()),
        )
    }
    /// Bytes of queued messages Claude Code has yet to take, or that a Stop
    /// took back out of its queue.
    pub(super) fn retained_bytes(&self) -> usize {
        self.submissions
            .values()
            .map(|submission| submission.deferred_bytes)
            .chain(self.held.iter().map(|held| held.bytes))
            .chain(self.staged_queue.iter().map(|(_, held)| held.bytes))
            .sum()
    }

    /// Forgets the oldest messages kept only for the chat's end where they
    /// would keep one of `bytes` from being sent beside `held` others.
    fn make_room(&mut self, held: usize, bytes: usize) {
        while self.submissions.len() + held >= chat::QueuedMessage::LIMIT
            || bytes > MAX_PAYLOAD.saturating_sub(self.retained_bytes())
        {
            if !self.shown_missing.is_empty() {
                let oldest = self.shown_missing.remove(0);
                self.submissions.remove(&oldest);
            } else if let Some(evict) = self
                .submissions
                .iter()
                .find(|(_, submission)| submission.missing && submission.deferred.is_none())
                .map(|(id, _)| id.clone())
            {
                self.submissions.remove(&evict);
            } else {
                break;
            }
        }
    }

    /// Lets go of a lost message the reader sends again as `input`, which
    /// stands for it: the chat's end must not give both back.
    fn forget_resent(&mut self, input: &QueuedInput) {
        if self.shown_missing.is_empty() {
            return;
        }
        let sent = input.recovery();
        self.shown_missing.retain(|lost| {
            let Some(submission) = self.submissions.get_mut(lost) else {
                return false;
            };
            let lost = submission.input.recovery();
            let again = lost.text == sent.text && lost.attachments == sent.attachments;
            if again {
                submission.deferred_bytes = 0;
            }
            !again
        });
    }

    /// Writes a prompt, or buffers `PromptMode::Queue` locally so a sign-in
    /// failure, usage limit, or Stop never races Claude Code popping its own
    /// `"later"` queue; `courier` marks one the courier steered in, and `id`
    /// is the ID to give it in place of a new random one.
    pub(super) fn submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        courier: bool,
        id: Option<uuid::Uuid>,
    ) -> Result<Step, String> {
        let route = if courier {
            PromptRoute::Courier
        } else {
            PromptRoute::Standard
        };
        self.submit_prompt_inner(text, attachments, mode, id, route)
    }

    /// Writes a buffered `PromptMode::Queue` message to Claude Code's stdin
    /// (`"priority": "later"`) so `interrupt { send_now: true }` can deliver
    /// it during a running turn.
    pub(super) fn write_queued_to_wire(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        id: Option<uuid::Uuid>,
    ) -> Result<Step, String> {
        self.submit_prompt_inner(
            text,
            attachments,
            PromptMode::Queue,
            id,
            PromptRoute::WireQueue,
        )
    }

    fn submit_prompt_inner(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        id: Option<uuid::Uuid>,
        route: PromptRoute,
    ) -> Result<Step, String> {
        let courier = route == PromptRoute::Courier;
        if !self.ready {
            return Err("Claude is still initializing".into());
        }
        if self.activity.is_busy() && mode == PromptMode::Send {
            return Err("Claude is busy; interrupt or wait before sending another prompt".into());
        }
        if mode != PromptMode::Send && !self.async_input {
            return Err(
                "This Claude version does not advertise verified async message delivery".into(),
            );
        }
        let held = if mode == PromptMode::Send {
            0
        } else {
            self.held.len()
        };
        self.make_room(held, 0);
        if self.submissions.len() + held >= chat::QueuedMessage::LIMIT {
            return Err("Too many pending Claude messages".into());
        }
        if text.len() > MAX_TEXT {
            return Err("Claude prompt exceeds the native transport limit".into());
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("A Claude prompt cannot be empty".into());
        }
        if matches!(text.split_whitespace().next(), Some("/resume" | "/fork")) {
            return Err(
                "Claude resume/fork commands require opening a separate native session".into(),
            );
        }
        let mut content = vec![json!({"type":"text", "text":text})];
        let mut payload_size = encoded_len(&content)?;
        let mut by_path = Vec::new();
        let mut inline_media = 0;
        // A queued message shares the retained input limit with those
        // already waiting, so what goes inline must fit beside them; the
        // rest goes by path rather than refusing the message.
        let inline_budget = if mode == PromptMode::Send {
            MAX_PAYLOAD
        } else {
            MAX_PAYLOAD.saturating_sub(self.retained_bytes())
        }
        .saturating_sub(FRAME_ROOM);
        for attachment in super::super::image_references::ordered(&text, &attachments)? {
            let attachment = crate::chat::attachment_assets::resolve(attachment)?;
            let path = super::super::file_references::absolute(&self.cwd, &attachment.path);
            // Claude Code tells the model its own copy's path.
            let marker = attachment
                .reference
                .as_ref()
                .map(|reference| {
                    super::super::image_references::caption(reference)
                        .map(|caption| json!({"type":"text", "text":caption}))
                })
                .transpose()?;
            let marker_size = marker
                .as_ref()
                .map(|marker| encoded_len(marker).map(|size| size + 1))
                .transpose()?
                .unwrap_or(0);
            // What doesn't fit beside what is already inline goes by its
            // path, rather than refusing the whole prompt.
            let route = if inline_media < MAX_INLINE_MEDIA {
                attachment_block(&path)?
            } else {
                Route::Path
            };
            let block = match route {
                Route::Inline(block)
                    if payload_size
                        .saturating_add(encoded_len(&block)? + 1)
                        .saturating_add(marker_size)
                        < inline_budget =>
                {
                    inline_media += 1;
                    block
                }
                Route::Inline(_) | Route::Path => {
                    let caption = super::super::file_references::caption(&path)?;
                    by_path.push(path);
                    json!({"type":"text", "text":caption})
                }
            };
            payload_size = payload_size.saturating_add(encoded_len(&block)? + 1);
            if let Some(marker) = marker {
                if block["type"] == "document" {
                    return Err("An image reference must accompany an actual image".into());
                }
                payload_size = payload_size.saturating_add(marker_size);
                content.push(marker);
            }
            if payload_size >= MAX_PAYLOAD {
                return Err(
                    "Combined Claude prompt and attachments must be smaller than 30 MiB".into(),
                );
            }
            content.push(block);
        }
        let id = id.unwrap_or_else(uuid::Uuid::new_v4).to_string();
        let mut frame = json!({"type":"user", "uuid":id, "parent_tool_use_id":null, "origin":{"kind":"human"}, "message":{"role":"user", "content":content}});
        if let Some(session) = &self.session_id {
            frame["session_id"] = json!(session);
        }
        if encoded_len(&frame)? >= MAX_PAYLOAD {
            return Err("Serialized Claude prompt must be smaller than 30 MiB".into());
        }
        let mut step = Step::default();
        if self.async_input {
            frame["priority"] = match mode {
                PromptMode::Send | PromptMode::Steer => "next",
                PromptMode::Queue => "later",
            }
            .into();
        }
        let deferred_bytes = if mode != PromptMode::Send {
            let bytes = encoded_len(&frame)?;
            self.make_room(held, bytes);
            if bytes > MAX_PAYLOAD.saturating_sub(self.retained_bytes()) {
                return Err("Claude queued messages exceed the 30 MiB retained input limit; wait for delivery or remove a queued message".into());
            }
            bytes
        } else {
            0
        };
        for attachment in &attachments {
            crate::chat::attachment_assets::retain(attachment)?;
        }
        // Every file this prompt hands over keeps its grant, however many
        // there are; only older prompts' files make way.
        let mut seen = HashSet::new();
        let fresh: Vec<PathBuf> = by_path
            .into_iter()
            .filter(|path| seen.insert(path.clone()))
            .collect();
        let keep = MAX_ATTACHED_FILES.max(fresh.len());
        self.attached_files.retain(|known| !seen.contains(known));
        self.attached_files.extend(fresh);
        while self.attached_files.len() > keep {
            self.attached_files.pop_front();
        }
        self.suggestion_turn = None;
        self.naming.observe(&text);
        step.events.push(Event::PromptSuggestionCleared);
        if mode == PromptMode::Queue && route != PromptRoute::WireQueue {
            let held_before = self.holds_for_reader();
            let input = QueuedInput::new(id, text, attachments, chat::QueueDelivery::NextTurn);
            self.forget_resent(&input);
            if self.held.is_empty() {
                self.held_state = if self.held_state == BufferedState::ForReader
                    || self
                        .submissions
                        .values()
                        .any(|submission| submission.hold == Some(Hold::ForReader))
                {
                    BufferedState::ForReader
                } else if self.held_state == BufferedState::ForUsageLimit
                    || self
                        .submissions
                        .values()
                        .any(|submission| submission.hold == Some(Hold::ForUsageLimit))
                {
                    BufferedState::ForUsageLimit
                } else if self.turn_sign_in_failed
                    || self
                        .submissions
                        .values()
                        .any(|submission| submission.hold == Some(Hold::ForSignIn))
                {
                    BufferedState::ForSignIn
                } else if self.restart_takes_queue() {
                    BufferedState::ForRestart
                } else {
                    BufferedState::NextTurn
                };
            }
            self.held.push(Held {
                input,
                bytes: deferred_bytes,
                seen_by_provider: false,
            });
            self.publish_hold_change(held_before, &mut step);
            step.events.push(self.queue_listing());
            step.prompt_queued = true;
            return Ok(step);
        }
        self.message(&frame, &mut step)?;
        if self.async_input {
            let delivery = if mode == PromptMode::Steer {
                chat::QueueDelivery::NextStep
            } else {
                chat::QueueDelivery::NextTurn
            };
            let input = QueuedInput::new(id.clone(), text, attachments, delivery);
            if !courier {
                self.forget_resent(&input);
            }
            let deferred = if mode != PromptMode::Send {
                let mut items = Vec::new();
                for event in std::mem::take(&mut step.events) {
                    if let Event::Item(item) = event {
                        items.push(item);
                    } else {
                        step.events.push(event);
                    }
                }
                // "next" input precedes "later" input; preserve admission
                // order within each priority instead of reversing steers.
                let position = if mode == PromptMode::Steer {
                    self.queued
                        .iter()
                        .position(|queued| {
                            self.submissions
                                .get(&queued.id)
                                .is_some_and(|submission| submission.mode == PromptMode::Queue)
                        })
                        .unwrap_or(self.queued.len())
                } else {
                    self.queued.len()
                };
                if !courier {
                    self.queued.insert(position, input.preview.clone());
                    step.events.push(self.queue_listing());
                }
                Some(items)
            } else {
                None
            };
            self.submissions.insert(
                id.clone(),
                Submission {
                    input,
                    mode,
                    deferred,
                    deferred_bytes,
                    admitted: false,
                    admitted_at: None,
                    courier,
                    released: false,
                    hold: None,
                    missing: false,
                },
            );
            if courier {
                self.courier.begin();
            }
        }
        step.writes.push(frame);
        if mode == PromptMode::Steer && self.compaction.take_requested().is_some() {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude accepted a steer before compaction could be confirmed".into(),
            ));
        }
        if !self.activity.is_busy() && mode == PromptMode::Send {
            // An untagged provider status can leave the turn reserved even
            // while the conversation is idle. This submission is a new turn.
            self.clear_between_turn_interrupts();
            self.start_turn(&mut step);
            self.turn_carriers.observe(&id);
            self.turn_prompt = Some(id.clone());
            self.turn_prompt_received = false;
            self.turn_prompt_queued = false;
            self.turn_sign_in_failed = false;
            self.autonomous_turn = false;
            self.turn_start.submit(id);
            self.status(true, WORKING, &mut step);
        }
        Ok(step)
    }
    /// Keeps the plan `id` proposes in planning with what the person wants
    /// changed. Claude reads a refusal as text alone, so files go with it in
    /// a message of the person's own, which is written first and so reaches
    /// Claude with the refusal. When that message can't be sent, neither is,
    /// and the plan stays open.
    pub(super) fn revise_plan(
        &mut self,
        id: String,
        text: String,
        attachments: Vec<Attachment>,
    ) -> Result<Step, String> {
        if !self.pending.get(&id).is_some_and(plan::is_plan) {
            return Err(chat::NO_PLAN.into());
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("Say what should change in the plan".into());
        }
        if attachments.is_empty() {
            return self.answer(id, chat::DENY.into(), plan::feedback(text));
        }
        let mut step = self.submit_prompt(text, attachments, PromptMode::Steer, false, None)?;
        let answered = self.answer(
            id,
            chat::DENY.into(),
            plan::feedback(REVISION_FOLLOWS.into()),
        )?;
        step.writes.extend(answered.writes);
        step.events.extend(answered.events);
        Ok(step)
    }
    pub(super) fn answer(
        &mut self,
        id: String,
        action: String,
        answers: Vec<Answer>,
    ) -> Result<Step, String> {
        if answers.len() > 32
            || answers.iter().any(|a| a.values.len() > 64)
            || answers
                .iter()
                .flat_map(|a| &a.values)
                .map(String::len)
                .sum::<usize>()
                > MAX_TEXT
        {
            return Err("Claude form response exceeds its bounded transport limit".into());
        }
        let raw = self
            .pending
            .get(&id)
            .ok_or("Claude request is stale, cancelled, or already answered")?;
        let request = &raw["request"];
        if string(request, "subtype") == "elicitation" {
            return self.answer_elicitation(id, action, answers);
        }
        if plan::is_plan(raw) {
            let response = plan::response(raw, &action, &answers)?;
            if encoded_len(&response)? >= MAX_PAYLOAD {
                return Err("Claude permission response must be smaller than 30 MiB".into());
            }
            let call = request["tool_use_id"].as_str().map(str::to_owned);
            if response["behavior"] == "deny" {
                self.answered_not_refused(call.clone());
            }
            // The session continues in the mode the approval names, which
            // Claude takes from it as it does from a mode set directly.
            let approved = response["updatedPermissions"][0]["mode"]
                .as_str()
                .map(str::to_owned);
            if let Some(call) = call
                && let Some(proposal) = self.proposals.iter_mut().find(|known| known.call == call)
            {
                proposal.approved = approved.clone();
            }
            let mut step = Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
                ],
                ..Step::default()
            };
            if let Some(mode) = approved {
                self.permission_mode(&mode, true, &mut step);
                self.mode_chosen(&mode, &mut step);
            } else {
                // Whoever keeps planning stays in plan mode.
                self.stay_in_mode(&mut step);
            }
            self.retire(id, &mut step);
            return Ok(step);
        }
        if string(request, "subtype") != "can_use_tool"
            || (request["requires_user_interaction"].as_bool() == Some(true)
                && string(request, "tool_name") != "AskUserQuestion")
        {
            return Err("This Claude request requires an unsupported local consent dialog; it cannot be generically approved or denied".into());
        }
        // What the person told Claude in refusing; nothing else takes a note.
        let note = denial_note(&answers)?;
        if !note.is_empty() && action != chat::DENY {
            return Err("A note to Claude is sent only with Deny".into());
        }
        let response = match action.as_str() {
            "deny" => {
                let message = if string(request, "tool_name") == "AskUserQuestion" {
                    "The user skipped these questions".to_owned()
                } else if note.is_empty() {
                    "The user denied this request".to_owned()
                } else {
                    format!("The user denied this request and said:\n{note}")
                };
                json!({"behavior":"deny", "message": message})
            }
            "allow" | "allow_session" => {
                let mut input = request["input"].clone();
                if string(request, "tool_name") == "AskUserQuestion" {
                    let fields = question_fields(&input)?;
                    if answers.len() != fields.len() {
                        return Err("Answer every Claude question before submitting".into());
                    }
                    let mut result = serde_json::Map::new();
                    for field in fields {
                        let matching: Vec<_> =
                            answers.iter().filter(|a| a.field == field.id).collect();
                        if matching.len() != 1 {
                            return Err(format!("Missing or duplicate answer for “{}”", field.id));
                        }
                        let values = &matching[0].values;
                        if values.is_empty()
                            || (!field.multiple && values.len() != 1)
                            || values.iter().any(|s| s.trim().is_empty())
                        {
                            return Err(format!("Invalid answer for “{}”", field.id));
                        }
                        result.insert(field.id, Value::String(values.join(", ")));
                    }
                    input
                        .as_object_mut()
                        .ok_or("Claude question input is not an object")?
                        .insert("answers".into(), Value::Object(result));
                } else if answers
                    .iter()
                    .any(|answer| answer.field != chat::DENIAL_NOTE)
                {
                    return Err("This Claude approval does not accept form answers".into());
                }
                let mut response = json!({"behavior":"allow", "updatedInput":input});
                if action == "allow_session" {
                    response["updatedPermissions"] = session_permission_suggestions(request)
                        .ok_or("This request has no safe scoped session permission suggestion")?;
                }
                response
            }
            _ => return Err("Unsupported Claude decision; explicitly allow or deny".into()),
        };
        if encoded_len(&response)? >= MAX_PAYLOAD {
            return Err("Claude permission response must be smaller than 30 MiB".into());
        }
        let mut step = Step {
            writes: vec![
                json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
            ],
            ..Step::default()
        };
        if action == "deny" && string(request, "tool_name") == "AskUserQuestion" {
            let call = request["tool_use_id"].as_str().map(str::to_owned);
            self.answered_not_refused(call);
        } else if action == "deny"
            && let Some(tool_use_id) = request["tool_use_id"].as_str()
        {
            let parent = request["parent_tool_use_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .or_else(|| raw["parent_tool_use_id"].as_str());
            let denial = json!({
                "tool_use_id": tool_use_id,
                "tool_name": request["tool_name"],
                "tool_input": request["input"],
                "decision_reason_type": "userDenied",
                "decision_reason": "You denied this request",
                "agent_id": request["agent_id"],
                "parent_tool_use_id": parent,
            });
            self.permission_denied(denial["parent_tool_use_id"].as_str(), &denial, &mut step)?;
        }
        self.allowed_for_session |= action == "allow_session";
        self.retire(id, &mut step);
        Ok(step)
    }
    /// Whether `request` asks only to read a file this conversation handed
    /// Claude by its path: the `Read` tool, on exactly that file. Any other
    /// tool, or any other path, asks the reader as usual.
    pub(super) fn reads_attached_file(&self, request: &Value) -> bool {
        string(request, "tool_name") == "Read"
            && request["input"]["file_path"].as_str().is_some_and(|file| {
                let file = Path::new(file);
                file.is_absolute()
                    && !file
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                    && self.attached_files.iter().any(|known| known == file)
            })
    }
    pub(super) fn permission(&mut self, raw: Value) -> Result<Step, String> {
        let id = required(&raw, "request_id")?.to_owned();
        if self.retired.contains(&id) || self.pending.contains_key(&id) {
            return Ok(Step::default());
        }
        if self.pending.len() >= MAX_PENDING {
            return Err("Too many pending Claude permission requests".into());
        }
        let request = &raw["request"];
        if string(request, "subtype") == "elicitation" {
            return self.elicitation(raw);
        }
        if string(request, "subtype") == "can_use_tool"
            && string(request, "tool_name") == plan::TOOL
            && request["input"].is_object()
        {
            let mut raw = raw;
            let (prompt, proposal) = plan::request(
                &id,
                &mut raw,
                self.plans.as_deref(),
                self.mode_before_plan.as_deref(),
            );
            self.proposals.retain(|known| known.call != proposal.call);
            self.proposals.push_back(proposal);
            while self.proposals.len() > plan::MAX_PROPOSALS {
                self.proposals.pop_front();
            }
            self.pending.insert(id, raw);
            return Ok(Step {
                events: vec![Event::Request(prompt)],
                ..Step::default()
            });
        }
        if string(request, "subtype") == "request_user_dialog"
            || (request["requires_user_interaction"].as_bool() == Some(true)
                && string(request, "tool_name") != "AskUserQuestion")
        {
            let message = "Claude requested a local-only or unsupported consent dialog. It remains pending; interrupt to cancel this turn.";
            let prompt = Request {
                kind: chat::RequestKind::Consent,
                id: id.clone(),
                title: "Unsupported Claude consent dialog".into(),
                description: format!("{message}\n\n{}", crate::chat::readable::value(request)),
                fields: vec![],
                actions: vec![],
                subject: None,
            };
            self.pending.insert(id, raw);
            return Ok(Step {
                events: vec![
                    Event::Request(prompt),
                    Event::Error {
                        message: message.into(),
                        fatal: false,
                    },
                ],
                ..Step::default()
            });
        }
        if string(request, "subtype") != "can_use_tool" {
            let error = format!(
                "Unsupported Claude control request: {}",
                string(request, "subtype")
            );
            return Ok(Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"error", "request_id":id, "error":error}}),
                ],
                events: vec![Event::Error {
                    message: error,
                    fatal: false,
                }],
                ..Step::default()
            });
        }
        let name = required(request, "tool_name")?;
        if !request["input"].is_object() {
            return Err("Claude permission request has malformed input".into());
        }
        if self.reads_attached_file(request) {
            return Ok(Step {
                writes: vec![
                    json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":{"behavior":"allow", "updatedInput":request["input"]}}}),
                ],
                ..Step::default()
            });
        }
        let question = name == "AskUserQuestion";
        let fields = if question {
            question_fields(&request["input"])?
        } else {
            // Claude reads a refusal's message, so the person can say why.
            vec![denial_note_field()]
        };
        let decision_reason = clean_permission_text(string(request, "decision_reason"));
        let sentences = [string(request, "description"), decision_reason.as_str()];
        let (description, subject) = if question {
            (
                if fields.len() == 1 {
                    crate::chat::CLAUDE_SINGLE_QUESTION_WAITING
                } else {
                    crate::chat::CLAUDE_QUESTION_WAITING
                }
                .to_owned(),
                None,
            )
        } else {
            if string(request, "agent_id").is_empty() {
                self.shell_place.saw(
                    string(request, "tool_use_id"),
                    name,
                    &request["input"],
                    &self.cwd,
                );
            }
            let runs_in = self.shell_place.unsaid(request);
            let place = unnamed_path(request)
                .map(|path| format!("Needs access to: {path}"))
                .unwrap_or_default();
            // Ahead of the block, which no fence in it may open early.
            let unknown = unknown_fields(request)
                .map(|fields| format!("{UNKNOWN_FIELDS}\n{}", fields.replace("```", "'''")))
                .unwrap_or_default();
            (
                permission_description(
                    name,
                    &request["input"],
                    &[&sentences[..], &[place.as_str(), unknown.as_str()]].concat(),
                    runs_in,
                ),
                Some(Box::new(permission_subject(
                    name, request, &sentences, runs_in,
                ))),
            )
        };
        // Claude answers questions through can_use_tool too, but the reader
        // is submitting answers, not granting permission to run a tool.
        let mut actions = vec![
            choice(
                "allow",
                match fields.len() {
                    _ if !question => "Allow once",
                    1 => "Submit answer",
                    _ => "Submit answers",
                },
            ),
            choice(
                "deny",
                match fields.len() {
                    _ if !question => "Deny",
                    1 => "Skip question",
                    _ => "Skip questions",
                },
            ),
        ];
        if !question && let Some(suggestions) = session_permission_suggestions(request) {
            let mut session = choice("allow_session", "Allow in this chat");
            let rules: Vec<String> = suggestions
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|suggestion| suggestion["rules"].as_array().into_iter().flatten())
                .map(|rule| rule_words(rule, string(&request["input"], "command")))
                .collect();
            session.description = format!("Allows {} until this chat closes.", rules.join(", "));
            actions.push(session);
        }
        let event = Request {
            kind: if question {
                chat::RequestKind::Question
            } else {
                chat::RequestKind::Approval
            },
            id: id.clone(),
            title: if question {
                if fields.len() == 1 {
                    "Claude question"
                } else {
                    "Claude questions"
                }
                .to_owned()
            } else {
                format!("Claude: {name}")
            },
            description,
            fields,
            actions,
            subject,
        };
        self.pending.insert(id, raw);
        Ok(Step {
            events: vec![Event::Request(event)],
            ..Step::default()
        })
    }
}
