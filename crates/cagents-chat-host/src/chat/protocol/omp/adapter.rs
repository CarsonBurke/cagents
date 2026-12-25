use super::*;

impl Adapter for Omp {
    fn provider_metadata(&self) -> super::super::ProviderMetadata {
        super::super::ProviderMetadata::Omp {
            approval_mode: self.approval_mode,
        }
    }

    fn courier_prompt(&mut self, command: Command) -> Result<Step, String> {
        let step = self.command(command)?;
        // Another agent's words use nothing offered to the reader.
        if let Some(prompt) = self.interactive_prompts.back_mut() {
            prompt.said.clear();
        }
        Ok(step)
    }

    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Interrupt)?;
        // Keep attribution separate from the provider's abort and its
        // existing admission/idle checks. Every press still sends an abort.
        let pending = if self.activity.turn_started() {
            &mut self.reader_aborts
        } else if !self.activity.is_compacting()
            && let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| {
                matches!(prompt.start, DirectStart::Submitted | DirectStart::Accepted)
            })
        {
            &mut prompt.reader_aborts
        } else {
            return Ok(step);
        };
        if pending.len() == MAX_READER_ABORTS {
            pending.pop_front();
        }
        pending.push_back(text(&step.writes[0], "id").into());
        Ok(step)
    }

    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        // OMP's abort reaches whichever turn it runs when it reads it, and
        // it starts what OMP itself queued by itself. It may also take back
        // what they steered with. Adapter-buffered prompts wait here until
        // this adapter dispatches them, so they do not block stopping.
        if !self.steers.is_empty() || !self.external_follow_ups.is_empty() {
            return Err(crate::chat::protocol::PERSON_QUEUED.into());
        }
        if !self.activity.turn_started() {
            return Err("Oh My Pi has no turn under way to stop".into());
        }
        self.command(Command::Interrupt)
    }

    fn queued_turn_pending(&self) -> bool {
        self.queued_turn_reserved
    }

    fn defer_queued_turn(&mut self) {
        debug_assert!(self.queued_turn_pending());
        self.queued_turn_reserved = false;
        self.activity.set_reserved(false);
    }

    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        if !self.queued_turn_pending() || self.queued.is_empty() {
            return Err("OMP has no reserved queued turn to prepare".into());
        }
        self.queued_turn_reserved = false;
        if let Err(error) = self.fence_previous_outcome() {
            self.activity.set_reserved(false);
            self.queue_held = true;
            return Err(error);
        }
        let queued = self.queued.pop_front().expect("checked non-empty");
        let mut step = Step::default();
        self.begin_held_queued_turn(queued, &mut step);
        Ok(step)
    }

    fn queued_turn_written(&mut self, request: u64) {
        self.staged_queue.remove(&request);
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        Some(
            self.staged_queue
                .values()
                .chain(&self.queued)
                .map(|queued| queued.input.recovery())
                .collect(),
        )
    }

    fn maintain_turn_outcome(&mut self, unknown: Option<chat::UnknownTurnOutcome>) {
        if let Some(saved) = &mut self.saved_outcome {
            saved.maintain(self.session_id.as_deref(), unknown, Instant::now());
        }
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        self.track_compaction = true;
        Ok(step)
    }

    fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
        let request = self.requests.get(request_id)?;
        // Submitting or cancelling answers this request alone; what a chosen
        // option means beyond it is only in the question's own words.
        let offered = request.actions.iter().any(|choice| choice.id == action);
        offered.then_some(false)
    }
    fn compaction_pending(&self) -> bool {
        self.compact_request.is_some()
    }

    fn compacting(&self) -> bool {
        self.activity.is_compacting()
    }

    fn unread_prompts(&self) -> chat::UnreadPrompts {
        if self.lost_track {
            return chat::UnreadPrompts::Lost;
        }
        chat::UnreadPrompts::Known(self.steers.iter().map(Handed::listed).collect())
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        if self.unresolved_legacy_slash.is_some() {
            return Err("Oh My Pi hasn't reported the previous slash command's result. It takes more work from other agents once the result shows in its chat. To go on meanwhile, start a new Oh My Pi agent.".into());
        }
        if self.activity.is_busy()
            || self.execution.is_some()
            || !self.queued.is_empty()
            || !matches!(
                &command,
                Command::Prompt {
                    mode: PromptMode::Send,
                    ..
                }
            )
        {
            return Err("A correlated OMP run requires one idle direct prompt".into());
        }
        if !self.supports_prompt_results
            && let Command::Prompt { text, .. } = &command
            && let Some(name) = slash_name(text)
        {
            let catalog = self.async_slash_commands.as_ref().ok_or(
                "Oh My Pi hasn't reported its slash commands yet. Try again once the command list loads.",
            )?;
            if catalog.get(name) == Some(&AsyncSlashCommand::CustomOrMcp) {
                return Err(format!(
                    "Upgrade Oh My Pi to run /{name} as a managed prompt. This version can't confirm which reply belongs to the command."
                ));
            }
        }
        let mut step = self.command(command)?;
        let prompt = step
            .writes
            .iter()
            .find(|frame| frame["type"] == "prompt")
            .ok_or("OMP did not create the prompt request")?;
        let request = text(prompt, "id").to_owned();
        let name = slash_name(text(prompt, "message"));
        let catalogued_extension = name.is_some_and(|name| {
            self.async_slash_commands
                .as_ref()
                .is_some_and(|catalog| catalog.get(name) == Some(&AsyncSlashCommand::Extension))
        });
        // On legacy OMP, a catalog update can arrive after its handler already
        // became available. A cache miss cannot make the next turn attributable.
        let slash_receipt_pending =
            catalogued_extension || (!self.supports_prompt_results && name.is_some());
        let key = format!("omp-request:{request}");
        self.take_interactive_prompt(&request);
        self.turn_error = TurnError::default();
        self.execution = Some(Execution {
            run,
            phase: ExecutionPhase::Submitted,
            usage_before: self.usage.clone(),
            session: self.session_id.clone(),
            request,
            slash_receipt_pending,
            catalogued_extension,
        });
        if slash_receipt_pending {
            step.execution_capture = Some(ExecutionCapture::Provisional);
        }
        step.events
            .insert(0, RunActivity::Started { key }.event(run));
        Ok(step)
    }
    fn execution_without_usage_at_exit(&self) -> Option<crate::model::RunId> {
        self.execution
            .as_ref()
            .filter(|execution| !execution.capturing() && !execution.settled())
            .map(|execution| execution.run)
    }

    fn initialize(&mut self) -> Result<Step, String> {
        let mut step = Step::default();
        self.publish_approval_mode(&mut step);
        Ok(step)
    }

    fn initialization_pending(&self) -> bool {
        !self.started
    }

    fn metadata_wake(&self) -> Option<MetadataWake> {
        let history = self.history_recovery_deadline.map(|deadline| {
            self.history_retry
                .as_ref()
                .and_then(|retry| retry.probe_at)
                .map_or(deadline, |probe| probe.min(deadline))
        });
        let outcome = self
            .saved_outcome
            .as_ref()
            .and_then(|saved| saved.retry_at());
        let earlier = self.earlier.as_ref().and_then(|earlier| earlier.wanted);
        history
            .into_iter()
            .chain(outcome)
            .chain(earlier)
            .min()
            .map(MetadataWake::retry)
    }

    fn refresh_metadata(&mut self) -> Option<Step> {
        let now = Instant::now();
        if let Some(saved) = &mut self.saved_outcome {
            saved.retry(self.session_id.as_deref(), now);
        }
        self.history_wake(now).or_else(|| self.earlier_page(now))
    }

    fn outcome_deadline(&self) -> Option<Instant> {
        self.direct_prompt
            .as_ref()?
            .stopped
            .as_ref()
            .map(|stopped| stopped.deadline)
    }

    fn expire_outcome(&mut self, now: Instant) -> Option<Step> {
        let running = self.activity.turn_is_busy() || self.activity.is_compacting();
        let stopped = self
            .direct_prompt
            .as_mut()?
            .stopped
            .as_mut()
            .filter(|stopped| stopped.deadline <= now)?;
        if !running {
            return Some(self.end_stopped_prompt());
        }
        // Only a reading said that OMP works, so no frame need say that it
        // has finished. Read again until it has.
        stopped.deadline = now + STOPPED_PROMPT_GRACE;
        let mut step = Step::default();
        step.writes.push(self.request("get_state"));
        Some(step)
    }

    fn leave_stopped_prompt(&mut self) -> Option<Step> {
        let running = self.activity.turn_is_busy() || self.activity.is_compacting();
        self.direct_prompt
            .as_ref()
            .filter(|prompt| prompt.stopping() && !running)?;
        Some(self.end_stopped_prompt())
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        // A background extension can be waiting on an answer in the session
        // whose history is recovering. Its exact request can still be used.
        let answers_pending = (self.history_retry.is_some()
            || self.history_recovery_deadline.is_some())
            && matches!(&command, Command::Answer { request_id, .. }
                if self.requests.contains_key(request_id));
        // A turn can run in a session whose history waits for it to end, as
        // after an extension moved OMP to a new one. Stopping needs neither.
        let stops_turn = self.started && command == Command::Interrupt;
        if !self.ready && !answers_pending && !stops_turn {
            if command == Command::Refresh && self.started && self.history_retry.is_some() {
                self.history_recovery_deadline
                    .get_or_insert(Instant::now() + HISTORY_RECOVERY_TIMEOUT);
                return Ok(self.refresh());
            }
            return Err("OMP is still initializing its structured connection.".into());
        }
        let mut step = Step::default();
        match command {
            Command::Prompt {
                text: message,
                attachments,
                mode,
            } => {
                if self.activity.is_busy() && mode == PromptMode::Send {
                    return Err(chat::failure::delivery::TURN_BEGAN.into());
                }
                if mode == PromptMode::Queue
                    && (self.activity.is_busy() || self.queue_held || !self.queued.is_empty())
                {
                    let queued = self.build_queued_prompt(message, attachments)?;
                    let typed = queued
                        .input
                        .full_text
                        .as_deref()
                        .unwrap_or(&queued.input.preview.text)
                        .to_owned();
                    self.queued.push_back(queued);
                    self.use_draft_offers(&typed, &mut step);
                    self.queue_changed(&mut step);
                    step.prompt_queued = true;
                    return Ok(step);
                }
                // Written for a turn that has just ended (with nothing held),
                // it starts the next one directly.
                let mode = if self.activity.is_busy() {
                    mode
                } else {
                    PromptMode::Send
                };
                if mode == PromptMode::Send
                    && !self.queued.is_empty()
                    && slash_name(&message).is_none()
                {
                    let new_prompt = self.build_queued_prompt(message, attachments)?;
                    self.fence_previous_outcome()?;
                    let typed = new_prompt
                        .input
                        .full_text
                        .as_deref()
                        .unwrap_or(&new_prompt.input.preview.text)
                        .to_owned();
                    self.queue_held = false;
                    self.queued.push_back(new_prompt);
                    let next = self.queued.pop_front().expect("checked non-empty");
                    self.begin_held_queued_turn(next, &mut step);
                    self.use_draft_offers(&typed, &mut step);
                    return Ok(step);
                }
                let kind = match mode {
                    PromptMode::Send => "prompt",
                    PromptMode::Steer => "steer",
                    PromptMode::Queue => unreachable!("queued prompts are buffered above"),
                };
                let (wire_message, images, _) =
                    Self::prepare_prompt_payload(&message, &attachments)?;
                for attachment in &attachments {
                    crate::chat::attachment_assets::retain(attachment)?;
                }
                self.fence_previous_outcome()?;
                let mut request = self.request(kind);
                request["message"] = wire_message.into();
                if !images.is_empty() {
                    request["images"] = images.into();
                }
                if mode == PromptMode::Send {
                    if slash_name(&message).is_none() {
                        self.queue_held = false;
                    }
                    let id = text(&request, "id").to_owned();
                    self.direct_prompt = Some(DirectPrompt {
                        id,
                        session: self.session_id.clone(),
                        start: DirectStart::Submitted,
                        abort_request: None,
                        reader_aborts: VecDeque::new(),
                        prepared: request["images"].is_array()
                            || slash_name(text(&request, "message")).is_some(),
                        stopped: None,
                        later: Vec::new(),
                        followed: false,
                    });
                    self.activity.set_reserved(true);
                    step.events.push(self.activity_status());
                } else {
                    self.send_after_stop(&request);
                    // Bounded by what a reader sends; the oldest goes first
                    // should OMP never report one.
                    if self.steers.len() == MAX_STEERS {
                        self.steers.pop_front();
                        self.lost_track = true;
                    }
                    let id = text(&request, "id").to_owned();
                    self.steers.push_back(Handed {
                        request: id,
                        sequence: self.sequence,
                        said: text(&request, "message").into(),
                        typed: message,
                        attachments,
                        images: request["images"].is_array(),
                        answered: None,
                        stop: None,
                        unclear: false,
                        doubted: false,
                        told: false,
                    });
                }
                self.track_interactive_prompt(&request);
                step.prompt_acknowledgement =
                    Some(PromptAcknowledgement::Pending(text(&request, "id").into()));
                step.writes.push(request);
            }
            Command::Interrupt => {
                // A steer would start OMP again, and OMP drops what it is
                // still taking in without saying so.
                let takes_back = self.restores_queue && !self.steers.is_empty();
                let request = self.request(if takes_back {
                    "abort_and_restore_queue"
                } else {
                    "abort"
                });
                self.overtake_unsettled();
                self.stop_requested = self.activity.turn_started();
                if !self.stop_requested && !self.queued.is_empty() {
                    self.queue_held = true;
                }
                if let Some(prompt) = &mut self.direct_prompt {
                    prompt.later.clear();
                    prompt.followed = false;
                }
                if !self.activity.turn_is_busy()
                    && let Some(prompt) = self.direct_prompt.as_mut().filter(|prompt| {
                        matches!(
                            prompt.start,
                            DirectStart::Submitted
                                | DirectStart::Accepted
                                | DirectStart::AwaitingLegacyIdle
                        )
                    })
                {
                    // OMP answers abort after draining agent work. A receiptless
                    // acceptance can hold admission even with no turn to abort.
                    // It answers in order, so by then it has accepted a prompt
                    // that was only submitted.
                    prompt.abort_request = Some(text(&request, "id").into());
                } else if self.stop_requested || self.legacy_pause {
                    self.parent_abort = Some(ParentAbort::Requested(text(&request, "id").into()));
                }
                step.writes.push(request);
            }
            // OMP cancels one background job only through the model's own
            // `hub` tool; its RPC offers no command that stops one subagent.
            Command::StopSubagent { .. } => {
                return Err("This OMP protocol cannot stop a single subagent".into());
            }
            Command::SetInterruptMode { mode } => {
                if !matches!(mode.as_str(), "immediate" | "wait") {
                    return Err("Choose immediate or wait for OMP steering".into());
                }
                let mut request = self.request("set_interrupt_mode");
                request["mode"] = mode.into();
                step.writes.push(request);
            }
            Command::RemoveQueued { id } => {
                if id.starts_with("omp-followup-") {
                    return Err(
                        "Oh My Pi cannot remove messages queued directly in Oh My Pi.".into(),
                    );
                }
                if !self.queued_here(&id) {
                    return Err("That message is no longer queued with Oh My Pi.".into());
                }
                let removed = if let Some(position) = self
                    .queued
                    .iter()
                    .position(|queued| queued.input.preview.id == id)
                {
                    self.queued.remove(position);
                    true
                } else {
                    false
                };
                if self.queued.is_empty() {
                    self.queue_held = false;
                }
                step.events
                    .push(Event::QueueRemoval(chat::QueueRemoval { id, removed }));
                self.queue_changed(&mut step);
            }
            Command::StartQueued { id } => {
                if id.starts_with("omp-followup-") {
                    return Err(
                        "Oh My Pi cannot start messages queued directly in Oh My Pi early.".into(),
                    );
                }
                let position = self
                    .queued
                    .iter()
                    .position(|queued| queued.input.preview.id == id)
                    .ok_or("That message is no longer queued with Oh My Pi.")?;
                if !self.activity.is_busy() {
                    self.fence_previous_outcome()?;
                    let queued = self.queued.remove(position).expect("checked position");
                    self.queue_held = false;
                    self.begin_held_queued_turn(queued, &mut step);
                } else {
                    let queued = self.queued.remove(position).expect("checked position");
                    self.queue_held = false;
                    self.queued.push_front(queued);
                    self.queue_changed(&mut step);
                }
            }
            Command::SendQueuedNow => {
                if self.activity.is_busy() {
                    return Err(
                        "Oh My Pi cannot send queued messages mid-turn; steer or wait for the current turn to finish."
                            .into(),
                    );
                }
                if !self.queued.is_empty() {
                    self.fence_previous_outcome()?;
                    self.queue_held = false;
                    let queued = self.queued.pop_front().expect("checked non-empty");
                    self.begin_held_queued_turn(queued, &mut step);
                } else {
                    self.queue_held = false;
                }
            }
            Command::ListBranches => step.writes.push(self.request("get_branch_messages")),
            Command::Branch { id } => {
                if self.activity.is_busy() { return Err("Branch requires an idle OMP conversation".into()); }
                let mut request = self.request("branch");
                request["entryId"] = id.ok_or("Choose the prompt to branch before")?.into();
                step.writes.push(request);
            }
            Command::Answer{request_id,action,answers} => {
                let request=self.requests.get(&request_id).ok_or("This OMP request is no longer pending.")?;
                let response=if action=="cancel" {json!({"type":"extension_ui_response","id":request_id,"cancelled":true})}
                else if action!="submit" {return Err("Unknown OMP interaction response.".into());}
                else if request.fields.is_empty() {json!({"type":"extension_ui_response","id":request_id,"confirmed":true})}
                else {json!({"type":"extension_ui_response","id":request_id,"value":answer_value(&answers)})};
                self.fence_previous_outcome()?;
                self.requests.remove(&request_id); step.writes.push(response); step.events.push(Event::RequestResolved{id:request_id});
            }
            Command::SetModel{model,reasoning} => {
                let (provider,id)=model.split_once('/').ok_or("Select a provider-qualified OMP model.")?;
                let mut request=self.request("set_model"); request["provider"]=provider.into(); request["modelId"]=id.into(); step.writes.push(request);
                if let Some(level)=reasoning {let mut request=self.request("set_thinking_level"); request["level"]=level.into();step.writes.push(request);}
            }
            Command::SetFastMode { .. } => return Err("Fast mode is not advertised by this OMP connection".into()),
            Command::SetPermissionMode{..} => return Err("Oh My Pi keeps the approval mode it started with for the whole session. Start a new session to use another.".into()),
            Command::Compact if self.compaction_pending() => {
                return Err("OMP is waiting for a compaction reply".into());
            }
            Command::Compact => step.writes.push(self.request("compact")),
            Command::ResumeAfterLogin { .. } => return Err("Live login verification is available for Codex chats".into()),
            Command::Refresh => return Ok(self.refresh()),
            Command::ReadTextCopy { .. } =>
                return Err("Text copies are served by the transcript cache".into()),
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } =>
                return Err("File changes are served by the transcript cache".into()),
            Command::LoadLater => return Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => return Err("History positions are served by the transcript cache".into()),
            Command::LoadEarlier => {
                let earlier = self.earlier.as_mut().ok_or("OMP history is loaded completely during connection.")?;
                earlier.wanted = Some(Instant::now());
                step.events.push(Event::HistoryLoading(true));
            }
            Command::SideQuestion(_) => return Err(crate::chat::SideQuestion::unavailable(crate::agent::Provider::Omp)),
            Command::RevisePlan { .. } => return Err(crate::chat::NO_PLAN.into()),
            Command::StopScheduled(_)
            | Command::RunMissed(_)
            | Command::ShowSchedule(_)
            | Command::RunScheduled { .. } => return Err(crate::chat::SCHEDULE_UNOWNED.into()),
            Command::DismissPermissionDenial { tool_use_id } => step.events.push(Event::PermissionDenialDismissed { tool_use_id }),
            Command::RefreshPermissions | Command::UpdatePermissionSettings { .. } => return Err("Permission rule settings are available for Claude sessions".into()),
            Command::Slash{command} => {
                self.fence_previous_outcome()?;
                let mut request = self.request("prompt");
                request["message"] = command.into();
                self.track_interactive_prompt(&request);
                self.send_after_stop(&request);
                step.writes.push(request);
            }
        }
        Ok(step)
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let pending_children = &self.child_requests;
        let mut frame = match self.chunks.read(frame, |prefix| {
            optional_child_history(prefix, pending_children)
        })? {
            chunks::Read::Pending => return Ok(Step::default()),
            chunks::Read::Frame(frame) => frame,
            chunks::Read::SkippedChild(request) => {
                return self.finish_oversized_child_history(&request);
            }
        };
        let mut step = Step::default();
        let mut execution_scope = self
            .execution
            .as_ref()
            .filter(|execution| execution.capturing())
            .map(|execution| execution.run);
        match text(&frame, "type") {
            "ready" => {
                let mut request = self.request("negotiate_protocol");
                request["protocolVersion"] = omp_rpc::PROTOCOL_VERSION.into();
                step.writes.push(request);
            }
            "response" => {
                if text(&frame, "command") == "get_subagent_messages" {
                    let Some(id) = self.child_requests.remove(text(&frame, "id")) else {
                        return Ok(step);
                    };
                    let messages = if frame["success"] == true {
                        self.child_loaded.insert(id.clone());
                        match frame
                            .get_mut("data")
                            .and_then(|data| data.get_mut("messages"))
                            .map(Value::take)
                        {
                            Some(Value::Array(messages)) => messages,
                            _ => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    self.finish_child_history(&id, messages, None, &mut step)?;
                    return Ok(step);
                }
                // Replies may arrive after a local extension has switched sessions.
                // Only the current state request and current page may mutate the view.
                let command = text(&frame, "command");
                // It stops the turn as an abort does, and is answered alike.
                let restored = command == "abort_and_restore_queue";
                let command = if restored { "abort" } else { command };
                if command == "prompt" {
                    let id = text(&frame, "id");
                    if let Some(slash) = self
                        .unresolved_legacy_slash
                        .take_if(|slash| slash.request == id)
                    {
                        if frame["success"] == false {
                            let reason = prompt_failure_reason(frame["error"].as_str(), None);
                            self.detached_failures
                                .retain(|failure| failure.request != id);
                            if self.previous_session_request(id) {
                                publish_detached_failure(
                                    id,
                                    &earlier_chat_failure(slash.chat.as_deref(), reason),
                                    &mut step,
                                );
                            } else {
                                publish_detached_failure(id, reason, &mut step);
                            }
                            return Ok(step);
                        }
                        if frame["success"] != true || frame["data"]["agentInvoked"] != false {
                            self.unresolved_legacy_slash = Some(slash);
                        }
                    }
                    let exact_result = self.execution.as_ref().is_some_and(|execution| {
                        execution.request == id && execution.observed_result().is_some()
                    });
                    if exact_result {
                        // A reordered response cannot replace exact terminal
                        // proof.
                        return Ok(step);
                    }
                }
                if matches!(command, "prompt" | "steer" | "follow_up")
                    && self.previous_session_request(text(&frame, "id"))
                {
                    // Nor can it report failure in a different conversation.
                    self.answer_retired_prompt(&frame, &mut step);
                    return Ok(step);
                }
                let state_request = if command == "get_state" {
                    let Some(request) = self
                        .state_request
                        .take_if(|request| frame["id"].as_str() == Some(request.id.as_str()))
                    else {
                        return Ok(step);
                    };
                    Some(request)
                } else {
                    None
                };
                let state_sequence = state_request
                    .as_ref()
                    .and_then(|request| self.request_sequence(&request.id));
                let roster_finished = if command == "get_subagents" {
                    let Some(request) = self
                        .children_request
                        .take_if(|request| frame["id"].as_str() == Some(request.id.as_str()))
                    else {
                        return Ok(step);
                    };
                    request.finished
                } else {
                    None
                };
                let history_page = if command == "get_messages_page" {
                    if !self
                        .history_request
                        .as_ref()
                        .is_some_and(|page| frame["id"].as_str() == Some(page.id.as_str()))
                    {
                        return Ok(step);
                    }
                    let now = Instant::now();
                    if self.history_recovery_deadline.is_some_and(|at| at <= now) {
                        return Ok(self.history_wake(now).unwrap_or_default());
                    }
                    self.history_request.take()
                } else {
                    None
                };
                let pending = match command {
                    "set_subagent_subscription" => Some(&mut self.subscription_request),
                    "get_branch_messages" => Some(&mut self.branch_request),
                    "compact" => Some(&mut self.compact_request),
                    _ => None,
                };
                if let Some(pending) = pending {
                    if pending.as_deref() != frame["id"].as_str() || pending.is_none() {
                        return Ok(step);
                    }
                    *pending = None;
                }
                let tracked_compaction =
                    command == "compact" && std::mem::take(&mut self.track_compaction);
                let parent_abort = command == "abort"
                    && self
                        .parent_abort
                        .take_if(|abort| {
                            matches!(abort, ParentAbort::Requested(id)
                            if frame["id"].as_str() == Some(id.as_str()))
                        })
                        .is_some();
                let mut reader_abort = false;
                let direct_abort = command == "abort"
                    && self.direct_prompt.as_mut().is_some_and(|prompt| {
                        let id = text(&frame, "id");
                        reader_abort = prompt.reader_aborts.iter().any(|request| request == id);
                        prompt
                            .abort_request
                            .take_if(|request| request.as_str() == id)
                            .is_some()
                    });
                let success = frame["success"].as_bool();
                if command == "abort" {
                    self.observe_abort_reply(
                        text(&frame, "id"),
                        success == Some(true),
                        parent_abort,
                        &mut step,
                    );
                    if let Some(stop) = self.request_sequence(text(&frame, "id")) {
                        if success == Some(true) && restored {
                            self.give_back_unread(stop, &frame["data"], &mut step);
                        } else if success == Some(true) {
                            self.tell_unread_steers(stop, &mut step);
                        }
                        self.answer_overtaking_stop(stop, &mut step);
                    }
                }
                if matches!(command, "steer" | "follow_up") {
                    let request = text(&frame, "id");
                    match success {
                        Some(true) => self.accept_handed(request, &mut step),
                        Some(false) => {
                            self.steers.retain(|steer| steer.request != request);
                            self.report_prompt_failure(request, text(&frame, "error"), &mut step);
                            return Ok(step);
                        }
                        None => return Ok(step),
                    }
                }
                if command == "prompt" {
                    let request = text(&frame, "id");
                    match success {
                        Some(true) => {
                            self.acknowledge_interactive_prompt(request, &mut step);
                            if frame["data"]["agentInvoked"] == false {
                                self.take_interactive_prompt(request);
                            }
                        }
                        Some(false) => {
                            self.report_prompt_failure(request, text(&frame, "error"), &mut step);
                            return Ok(step);
                        }
                        None => return Ok(step),
                    }
                }
                if success != Some(true) {
                    let error = text(&frame, "error");
                    if let Some(page) = history_page {
                        match (success, text(&frame, "code")) {
                            (Some(false), "session_busy") => {
                                return Ok(self.retry_history(page, false, Instant::now()));
                            }
                            (Some(false), "stale_cursor") => {
                                return Ok(self.retry_history(page, true, Instant::now()));
                            }
                            _ => return Ok(self.fail_history(page.cursor, error.into())),
                        }
                    }
                    if let Some(requested) = state_sequence {
                        self.settle_overtaken(requested, &Value::Null, &mut step);
                    }
                    if command == "get_state" && self.history_recovery_deadline.is_some() {
                        let mut failed = self.fail_history(None, error.into());
                        failed.prompt_acknowledgement = step.prompt_acknowledgement;
                        return Ok(failed);
                    }
                    if tracked_compaction {
                        step.compaction = Some(if success == Some(false) {
                            CompactionOutcome::Failed(if error.is_empty() {
                                "OMP compaction failed".into()
                            } else {
                                error.into()
                            })
                        } else {
                            CompactionOutcome::Unconfirmed(
                                "OMP did not report whether compaction succeeded".into(),
                            )
                        });
                    }
                    // The conversation takes commands only once these have
                    // answered, so one that fails leaves it never ready; it
                    // ends with the reason rather than waiting on nothing.
                    let fatal =
                        !self.started && matches!(command, "negotiate_protocol" | "get_state");
                    step.events.push(Event::Error {
                        message: error.into(),
                        fatal,
                    });
                    if parent_abort {
                        step.events.push(self.activity_status());
                    }
                    return Ok(step);
                }
                let data = &frame["data"];
                if command == "prompt" && data["agentInvoked"].as_bool() != Some(false) {
                    self.accept_direct_prompt(text(&frame, "id"), &mut step);
                }
                if matches!(command, "prompt" | "steer" | "follow_up")
                    && data["agentInvoked"].as_bool() != Some(false)
                {
                    self.follow_stopped_prompt(text(&frame, "id"), &mut step);
                }
                if command == "prompt"
                    && let Some(execution) = self.execution.as_mut().filter(|execution| {
                        frame["id"].as_str() == Some(execution.request.as_str())
                    })
                {
                    execution.accept();
                    if data["agentInvoked"] == true
                        && execution.slash_receipt_pending
                        && (execution.catalogued_extension
                            || matches!(execution.phase, ExecutionPhase::Accepted))
                    {
                        let probe = execution.settled();
                        execution.confirm_slash_command(&mut step);
                        if probe && !step.writes.iter().any(|frame| frame["type"] == "get_state") {
                            step.writes.push(self.request("get_state"));
                        }
                    }
                }
                match command {
                    "negotiate_protocol" => step = self.refresh(),
                    "abort" if direct_abort => {
                        self.stop_direct_prompt(reader_abort, &mut step);
                        if !self.queued.is_empty() {
                            self.queue_held = true;
                        }
                        step.events.push(self.activity_status());
                    }
                    "abort" if parent_abort && self.legacy_pause => {
                        let run = match &self.execution {
                            None => None,
                            // The exact prompt ACK can arrive after the loop
                            // starts. It allows Stop to release that prompt
                            // without giving it custody of the loop's output.
                            Some(execution)
                                if execution.session.is_some()
                                    && execution.session == self.session_id
                                    && matches!(
                                        execution.phase,
                                        ExecutionPhase::Observing {
                                            start: ObservedStart::Acknowledged
                                                | ObservedStart::AcceptedDuringLoop,
                                            ..
                                        }
                                    ) =>
                            {
                                Some(execution.run)
                            }
                            Some(_) => return Ok(step),
                        };
                        self.parent_abort = Some(ParentAbort::AwaitingIdle { run });
                        step.writes.push(self.request("get_state"));
                    }
                    // Whether OMP still holds it, or a hook of its own dealt
                    // with it.
                    "steer" | "follow_up" => {
                        step.writes.push(self.request("get_state"));
                    }
                    "get_state" => {
                        let Some(request) = state_request else {
                            return Ok(step);
                        };
                        let mut requested_at = Some(request.activity);
                        let id = text(data, "sessionId");
                        if id.is_empty() {
                            return Err("OMP did not identify its conversation.".into());
                        }
                        if self
                            .expected_session
                            .as_deref()
                            .is_some_and(|expected| expected != id)
                        {
                            return Err(
                                "OMP resumed a different conversation; refusing native control."
                                    .into(),
                            );
                        }
                        self.expected_session = None;
                        // OMP added isSettled alongside correlated model results.
                        self.supports_prompt_results |= data["isSettled"].is_boolean();
                        let mut cleared_queued = false;
                        if self
                            .session_id
                            .as_deref()
                            .is_some_and(|previous| previous != id)
                        {
                            self.cancel_stopped_execution(&mut step);
                            self.settle_switched_run(data.get("isSettled").is_none(), &mut step);
                            self.session_title = None;
                            self.previous_session_sequence = self.sequence;
                            requested_at = self.activity.switch_conversation(request.activity);
                            self.direct_prompt = None;
                            // OMP still answers those it hasn't.
                            self.interactive_prompts
                                .retain(|prompt| !prompt.acknowledged);
                            self.parent_abort = None;
                            self.reader_aborts.clear();
                            self.reader_abort_accepted = false;
                            self.legacy_pause = false;
                            self.ready = false;
                            self.clear_history(&mut step);
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.switch_session();
                            }
                            self.messages = MessageKeys::default();
                            self.loop_end = None;
                            self.stop_requested = false;
                            self.turn_error = TurnError::default();
                            self.confirm_session_settled = false;
                            self.requests.clear();
                            self.calls.clear();
                            self.call_order.clear();
                            self.clear_children();
                            self.branch_request = None;
                            self.configured_reasoning = None;
                            self.plan.clear();
                            self.usage = chat::Usage::default();
                            self.reset_conversation(
                                "OMP changed the current conversation.",
                                &mut step,
                            );
                            step.events.push(Event::Ready(false));
                            // After the reset, which clears what is shown.
                            cleared_queued = self.leave_handed(
                                state_sequence.unwrap_or(self.sequence),
                                data,
                                &mut step,
                            );
                        }
                        self.session_id = Some(id.into());
                        self.session_file = data["sessionFile"].as_str().map(Into::into);
                        // Every release that counts these has the Stop that
                        // gives the queue back; no release says so itself.
                        self.restores_queue = data["queuedMessages"]["liveSteered"].is_u64();
                        if let Some(requested) = state_sequence {
                            self.settle_overtaken(requested, data, &mut step);
                            self.forget_read(requested, data);
                        }
                        self.doubt_live_steers(&data["queuedMessages"]["liveSteered"]);
                        let streaming = data["isStreaming"].as_bool();
                        let compacting = data["isCompacting"].as_bool();
                        let idle = streaming == Some(false) && compacting == Some(false);
                        let legacy_idle = idle
                            && !self.supports_prompt_results
                            && data.get("isSettled").is_none()
                            && data["queuedMessageCount"].as_u64().unwrap_or(0) == 0;
                        let current = requested_at == Some(self.activity.stamp());
                        if let Some(requested_at) = requested_at {
                            let settled = current
                                && self.confirm_session_settled
                                && data["isSettled"] == true;
                            let stop = self.parent_abort.take_if(|abort| {
                                idle && current && matches!(abort, ParentAbort::AwaitingIdle { .. })
                            });
                            self.activity
                                .observe_snapshot(requested_at, streaming, compacting);
                            if settled {
                                self.end_parent_turn(None, &mut step);
                            } else if let Some(ParentAbort::AwaitingIdle { run }) = stop
                                && (run.is_none() || !self.supports_prompt_results)
                            {
                                self.legacy_pause = false;
                                self.stop_requested = false;
                                let failed_prompt = self.failed_prompt.take();
                                self.confirm_session_settled = false;
                                if let Some(Execution {
                                    phase: ExecutionPhase::Settled { yielded, .. },
                                    ..
                                }) = &mut self.execution
                                {
                                    *yielded = None;
                                }
                                let retired = self.retire_parent_turn();
                                if !self.queued.is_empty() {
                                    self.queue_held = true;
                                }
                                if retired {
                                    TurnBoundary::Settled.publish(&mut step.events);
                                }
                                // 18.2.9 can rewrite a terminal end as this
                                // pause. Stop ends the parent turn and leaves
                                // the prompt's outcome unknown.
                                if let Some(run) = run
                                    && let Some(execution) = self.execution.take_if(|execution| {
                                        execution.run == run
                                            && execution.session.as_deref() == Some(id)
                                    })
                                {
                                    step.execution_without_usage = Some(execution.run);
                                    self.finish_legacy_execution(
                                        execution,
                                        crate::notifications::Kind::Interrupted,
                                        &mut step,
                                    );
                                } else if retired {
                                    // A turn of the reader's own, with no run
                                    // to answer for it, still says so. A prompt
                                    // that failed before the stop stays failed.
                                    let outcome = match failed_prompt {
                                        Some(failed) => {
                                            if self.turn_error.key.is_none() {
                                                self.turn_error.key = failed.key;
                                            }
                                            self.turn_error.report(
                                                crate::notifications::Kind::Failed,
                                                Some(&failed.reason),
                                                Some(failed.request.as_str()),
                                                &mut step,
                                            );
                                            crate::notifications::Kind::Failed
                                        }
                                        None => crate::notifications::Kind::Interrupted,
                                    };
                                    TurnBoundary::Finished { key: None, outcome }
                                        .publish(&mut step.events);
                                }
                            }
                        }
                        let mut legacy_settled = false;
                        if current
                            && legacy_idle
                            && !self.activity.turn_is_busy()
                            && let Some(prompt) = self.direct_prompt.as_ref().filter(|prompt| {
                                prompt.session.as_deref() == Some(id)
                                    && matches!(prompt.start, DirectStart::AwaitingLegacyIdle)
                                    && prompt.abort_request.is_none()
                                    && prompt.stopped.is_none()
                            })
                        {
                            // The exact prompt has an ACK and no remaining
                            // activity. A legacy peer supplies no outcome for
                            // the uncorrelated terminal frame.
                            if let Some(execution) = self.execution.take_if(|run| {
                                run.request == prompt.id && run.legacy_outcome(id).is_none()
                            }) {
                                step.execution_without_usage = Some(execution.run);
                                self.finish_legacy_execution(
                                    execution,
                                    crate::notifications::Kind::Interrupted,
                                    &mut step,
                                );
                            }
                            self.release_direct_prompt();
                            legacy_settled = true;
                        }
                        if self.activity.awaits_snapshot() {
                            step.writes.push(self.request("get_state"));
                        } else {
                            self.load_history_when_idle(&mut step);
                        }
                        if let Some(text) = self.branch_draft.take() {
                            self.suggest_draft(text, &mut step);
                        }
                        if let Some(mode) = data["interruptMode"].as_str() {
                            step.events.push(Event::InterruptMode(mode.into()));
                        }
                        if let Some(messages) = data["queuedMessages"]["followUp"].as_array() {
                            self.external_follow_ups = messages
                                .iter()
                                .take(chat::QueuedMessage::LIMIT)
                                .filter_map(|message| message.as_str().map(str::to_owned))
                                .collect();
                            self.queue_changed(&mut step);
                        } else if cleared_queued {
                            self.queue_changed(&mut step);
                        }
                        let title = session_title(&data["sessionName"]);
                        if title.is_some() {
                            self.session_title.clone_from(&title);
                        }
                        step.events.push(Event::Session {
                            id: id.into(),
                            title,
                        });
                        step.events.push(if self.ready {
                            self.activity_status()
                        } else {
                            Event::Status {
                                busy: self.activity.is_busy(),
                                detail: "Loading conversation".into(),
                            }
                        });
                        step.events.push(Event::Capabilities(chat::Capabilities {
                            steer: true,
                            queue: true,
                            queue_remove: true,
                            queue_start: true,
                            queue_holds: true,
                            attachments: true,
                            compact: true,
                            model_selection: true,
                            reasoning_selection: true,
                            permission_modes: Vec::new(),
                            skill_reach: chat::SkillReach::First,
                            interrupt_modes: vec!["immediate".into(), "wait".into()],
                            branch: true,
                            ..chat::Capabilities::default()
                        }));
                        self.active_model = model_id(&data["model"]).map(|id| chat::ActiveModel {
                            label: data["model"]["name"].as_str().unwrap_or(&id).to_owned(),
                            id,
                            reasoning: self
                                .configured_reasoning
                                .clone()
                                .or_else(|| data["thinkingLevel"].as_str().map(str::to_owned)),
                            default_reasoning: None,
                            aliases: Vec::new(),
                        });
                        step.events
                            .push(Event::ActiveModel(self.active_model.clone()));
                        step.events.push(Event::Models {
                            acp_reasoning_observed: None,
                            models: Vec::new(),
                            selected: model_id(&data["model"]),
                            reasoning: self
                                .configured_reasoning
                                .clone()
                                .or_else(|| data["thinkingLevel"].as_str().map(str::to_owned)),
                        });
                        // A list all done was finished before this was asked.
                        if !self.plan.is_empty()
                            || deliveries::plan(&data["todoPhases"]).is_some_and(|steps| {
                                steps
                                    .iter()
                                    .any(|step| step.status != chat::PlanState::Done)
                            })
                        {
                            self.publish_plan(&data["todoPhases"], &mut step);
                        }
                        let usage = &data["contextUsage"];
                        self.usage.context_tokens = usage["tokens"].as_u64().unwrap_or(0);
                        self.usage.context_limit = usage["contextWindow"].as_u64().unwrap_or(0);
                        step.events.push(Event::Usage(self.usage.clone()));
                        // OMP added isSettled and prompt_result together. A modern
                        // idle snapshot can precede the exact prompt outcome.
                        if current
                            && legacy_idle
                            && !self.activity.is_busy()
                            && let Some(outcome) = self
                                .execution
                                .as_ref()
                                .and_then(|execution| execution.legacy_outcome(id))
                            && let Some(execution) = self.execution.take()
                        {
                            self.finish_legacy_execution(execution, outcome, &mut step);
                            legacy_settled = true;
                        }
                        if legacy_settled
                            && !self.activity.is_busy()
                            && !self.queue_held
                            && !self.queued.is_empty()
                        {
                            self.reserve_queued_turn();
                            if self.ready {
                                step.events.push(self.activity_status());
                            }
                        }
                    }
                    "get_available_models" => {
                        step.events.push(Event::Models {
                            acp_reasoning_observed: None,
                            models: omp_rpc::models(data),
                            selected: None,
                            reasoning: None,
                        });
                    }
                    "get_subagents" => {
                        let Some(finished) = roster_finished else {
                            self.request_child_roster(&mut step);
                            return Ok(step);
                        };
                        for agent in data["subagents"]
                            .as_array()
                            .or_else(|| data.as_array())
                            .into_iter()
                            .flatten()
                            .filter(|agent| !finished.contains(text(child_progress(agent), "id")))
                            .take(MAX_CHILDREN)
                        {
                            self.child_metadata(agent, false, &mut step)?;
                        }
                    }
                    "set_subagent_subscription" => {
                        self.subscribed = text(data, "level") == "events"
                    }
                    "set_interrupt_mode" => step.writes.push(self.request("get_state")),
                    "get_branch_messages" => {
                        let points = data["messages"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .rev()
                            .take(128)
                            .filter_map(|point| {
                                Some(chat::BranchPoint {
                                    id: point["entryId"].as_str()?.into(),
                                    label: crate::account::clean_label(point["text"].as_str()?)?,
                                })
                            })
                            .collect();
                        step.events.push(Event::BranchPoints(points));
                    }
                    "branch" => {
                        if data["cancelled"] != true {
                            self.ready = false;
                            step.events.push(Event::Ready(false));
                            self.clear_history(&mut step);
                            self.branch_request = None;
                            self.clear_children();
                            step.writes.push(self.request("get_state"));
                            self.branch_draft = data["text"].as_str().map(str::to_owned);
                        }
                    }
                    "get_available_commands" => step.events.extend(self.command_catalog(data)),
                    "get_messages_page" => {
                        let messages = data["messages"].as_array();
                        let cursor = &data["nextCursor"];
                        if messages.is_none() || !(cursor.is_string() || cursor.is_null()) {
                            self.history_opening = None;
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.clear_history();
                            }
                        }
                        for message in messages.into_iter().flatten() {
                            if text(message, "role") == "user"
                                && let Some(error) = self.history_turn_error.take()
                            {
                                step.events.push(Event::Item(error.into_item()));
                            }
                            // A later prompt starts a new exchange, so an
                            // earlier failure no longer explains the last one.
                            if is_exchange_message(message)
                                && let Some(error) = &mut self.history_error
                            {
                                *error = assistant_error_reason(message).map(str::to_owned);
                            }
                            if self.compacted_at.is_none()
                                && text(message, "role") == "compactionSummary"
                            {
                                self.compacted_at = message["timestamp"].as_i64();
                            }
                            let key = self.messages.saved(message, &mut self.history_messages);
                            if is_exchange_message(message) {
                                self.history_turn_error = AssistantError::new(message, &key);
                            }
                            if let Some(saved) = &mut self.saved_outcome {
                                saved.history_item(message, &key);
                            }
                            let items = self.message_items(message, &key);
                            self.observe_history_steps(&items);
                            if let Some(opening) = &mut self.history_opening {
                                for item in &items {
                                    chat::OpeningTitle::observe(opening, item);
                                }
                            }
                            step.events.extend(items.into_iter().map(Event::Item));
                        }
                        if let Some(cursor) = cursor.as_str() {
                            step.writes.push(self.history_page(Some(cursor)));
                        } else {
                            if let Some(error) = self.history_turn_error.take() {
                                step.events.push(Event::Item(error.into_item()));
                            }
                            self.history_messages = MessageOccurrences::default();
                            self.stop_history_steps(&mut step);
                            if self.history_recovery_deadline.take().is_some() {
                                step.events.push(Event::HistoryRecovered);
                            }
                            self.offer_earlier(&mut step);
                            if let Some(opening) = self.history_opening.take() {
                                // Unless what was kept names the conversation,
                                // the first message does, once it is read.
                                let complete = self.earlier.is_none()
                                    || opening.as_ref().is_some_and(|title| !title.provisional());
                                if let Some(title) = opening {
                                    step.events.push(Event::OpeningTitle(title));
                                }
                                if complete {
                                    step.events.push(Event::OpeningHistoryComplete);
                                }
                            }
                            let error = self.history_error.take().flatten();
                            if let (Some(saved), Some(session)) =
                                (&mut self.saved_outcome, &self.session_id)
                                && let Some(outcome) =
                                    saved.finish_history(session, !self.activity.is_busy())
                            {
                                step.events.push(Event::UnknownTurnRestored(outcome));
                            }
                            if !self.activity.is_busy()
                                && let Some(message) = error
                            {
                                step.events.push(Event::Error {
                                    message,
                                    fatal: false,
                                });
                            }
                            self.ready = true;
                            self.started = true;
                            step.events.push(Event::Ready(true));
                            step.events.push(self.activity_status());
                        }
                    }
                    "get_session_stats" => {
                        let tokens = &data["tokens"];
                        self.usage.input_tokens = tokens["input"].as_u64().unwrap_or(0);
                        self.usage.output_tokens = tokens["output"].as_u64().unwrap_or(0);
                        self.usage.cost_microusd = data["cost"]
                            .as_f64()
                            .filter(|n| n.is_finite() && *n >= 0.0)
                            .map(|n| (n * 1_000_000.0) as u64);
                        step.events.push(Event::Usage(self.usage.clone()));
                    }
                    "set_model" | "set_thinking_level" | "compact" => {
                        step = self.refresh();
                        if command == "compact" {
                            self.publish_compaction(data, &mut step);
                        }
                        if tracked_compaction {
                            // OMP replies after its manual compaction completes.
                            step.compaction = Some(CompactionOutcome::Completed);
                        }
                    }
                    "prompt" if data["agentInvoked"].as_bool() == Some(false) => {
                        let id = text(&frame, "id");
                        let direct_stopped = self.direct_prompt_stopped(id);
                        let resolved = self.observe_direct_prompt(DirectEvidence::Resolved(id));
                        if resolved && !self.queued.is_empty() {
                            if direct_stopped {
                                self.queue_held = true;
                            } else if !self.activity.is_busy() && !self.queue_held {
                                self.reserve_queued_turn();
                            }
                        }
                        let refresh = self.refresh();
                        step.writes.extend(refresh.writes);
                        step.events.extend(refresh.events);
                        if resolved {
                            step.events.push(self.activity_status());
                        }
                        self.finish_uncaptured_execution(
                            id,
                            crate::notifications::Kind::Succeeded,
                            None,
                            &mut step,
                        );
                    }
                    _ => {}
                }
            }
            "queue_update" => {
                self.doubt_live_steers(&frame["liveSteered"]);
                step.writes.push(self.request("get_state"));
            }
            kind @ ("message_start" | "message_end") => {
                if kind == "message_start" && text(&frame["message"], "role") == "user" {
                    step.writes.push(self.request("get_state"));
                }
                let message = &frame["message"];
                let key = self.messages.live(kind, message);
                // Only an assistant stop reason describes the turn outcome;
                // a failed tool can be recovered from in the same turn.
                if kind == "message_end" && text(message, "role") == "assistant" {
                    self.loop_end = LoopEnd::from_message(message);
                    if let Some(reason) = assistant_error_reason(message) {
                        self.turn_error.reply = Some(reason.to_owned());
                        self.turn_error.key = Some(key.clone());
                    } else {
                        self.turn_error.reply = None;
                        self.turn_error.key = None;
                    }
                }
                if (kind == "message_end" || text(message, "role") == "user")
                    && let Some(saved) = &mut self.saved_outcome
                {
                    saved.live_item(message, &key);
                }
                let items = self.message_items(message, &key);
                if text(message, "role") == "user"
                    && message["steering"] == true
                    && kind == "message_start"
                    && message["attribution"] != "agent"
                {
                    let said = content_text(&message["content"]);
                    self.read_steer(&said, &mut step);
                }
                step.events.extend(items.into_iter().map(Event::Item));
            }
            "message_update" => {
                let event = &frame["assistantMessageEvent"];
                let kind = text(event, "type");
                let message = stream_message(&frame);
                if matches!(kind, "text_delta" | "thinking_delta") {
                    let key = self.messages.live("message_update", message);
                    step.events.push(Event::TextDelta {
                        id: format!("{key}:{}", event["contentIndex"].as_u64().unwrap_or(0)),
                        role: Role::Assistant,
                        thinking: kind == "thinking_delta",
                        delta: text(event, "delta").into(),
                    });
                }
            }
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                let id = text(&frame, "toolCallId").to_owned();
                let name = text(&frame, "toolName");
                if text(&frame, "type") == "tool_execution_end" {
                    let status = if frame["isError"].as_bool() == Some(true) {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Succeeded
                    };
                    let result = &frame["result"];
                    let content = self.result(
                        &id,
                        name,
                        content_text(&result["content"]),
                        &result["details"],
                        status,
                    );
                    step.events.extend(
                        self.tool_items(&id, content, &result["content"])
                            .into_iter()
                            .map(Event::Item),
                    );
                    if name == "todo" {
                        self.publish_plan(&result["details"]["phases"], &mut step);
                    }
                } else {
                    let content = self.running(
                        &id,
                        name,
                        &frame["args"],
                        content_text(&frame["partialResult"]["content"]),
                    );
                    step.events.push(Event::Item(Item {
                        id: format!("tool:{id}"),
                        role: Role::Assistant,
                        content,
                        started_at: None,
                        at: None,
                    }));
                }
            }
            "command_output" => {
                self.sequence += 1;
                step.events.push(Event::Item(Item {
                    id: format!("command:{}", self.sequence),
                    role: Role::System,
                    content: ItemContent::Text {
                        text: text(&frame, "text").into(),
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }));
            }
            // OMP's own preview of a call still being written, laid out for its
            // terminal; the call follows whole.
            "tool_stream_update" => {}
            "auto_retry_start" => {
                let attempt = frame["attempt"].as_u64().unwrap_or(1);
                // One row tells a round of retries, whichever it is at.
                if attempt <= 1 || self.retries == 0 {
                    self.retries += 1;
                }
                let of = frame["maxAttempts"]
                    .as_u64()
                    .map(|most| format!(" of {most}"))
                    .unwrap_or_default();
                step.events.push(Event::Item(deliveries::notice(
                    format!(
                        "{}{}:{}",
                        chat::OMP_RETRY_PREFIX,
                        self.process_tag.0,
                        self.retries
                    ),
                    format!("The model didn't answer · retry {attempt}{of}"),
                    text(&frame, "errorMessage").trim(),
                )));
            }
            "retry_fallback_applied" => {
                self.sequence += 1;
                step.events.push(Event::Item(deliveries::notice(
                    format!("notice:{}", self.sequence),
                    format!(
                        "Switched from {} to {} after an error",
                        text(&frame, "from"),
                        text(&frame, "to")
                    ),
                    "",
                )));
                step.writes.push(self.request("get_state"));
            }
            // Routine ones say what OMP is about to do.
            "notice" if matches!(text(&frame, "level"), "warning" | "error") => {
                let (summary, body) = deliveries::headed(text(&frame, "message"));
                if !summary.is_empty() {
                    self.sequence += 1;
                    step.events.push(Event::Item(deliveries::notice(
                        format!("notice:{}", self.sequence),
                        summary,
                        body,
                    )));
                }
            }
            "subagent_lifecycle" | "subagent_progress" => {
                let payload = &frame["payload"];
                let started =
                    frame["type"] == "subagent_lifecycle" && payload["status"] == "started";
                self.child_metadata(payload, started, &mut step)?;
            }
            "subagent_event" => {
                self.child_frame(
                    text(&frame["payload"], "id"),
                    ChildFrame::Content(frame["payload"]["event"].clone()),
                    &mut step,
                )?;
            }
            "thinking_level_changed" => {
                self.configured_reasoning = frame["configured"]
                    .as_str()
                    .or_else(|| frame["thinkingLevel"].as_str())
                    .map(str::to_owned);
                step.events.push(Event::Models {
                    acp_reasoning_observed: None,
                    models: Vec::new(),
                    selected: None,
                    reasoning: self.configured_reasoning.clone(),
                });
                if let Some(model) = self.active_model.as_mut() {
                    model.reasoning = self.configured_reasoning.clone();
                    step.events
                        .push(Event::ActiveModel(self.active_model.clone()));
                }
            }
            "agent_start" => {
                self.parent_abort = None;
                self.legacy_pause = false;
                let resumed = self.activity.paused();
                let started = self.activity.start_turn();
                if started || resumed {
                    self.confirm_session_settled = false;
                    self.loop_end = None;
                    self.stop_requested = false;
                    self.reader_abort_accepted = false;
                    self.turn_error = TurnError::default();
                    self.history_error = None;
                }
                if started {
                    if let Some(saved) = &mut self.saved_outcome {
                        saved.start(self.session_id.as_deref());
                    }
                    self.reader_aborts = self
                        .direct_prompt
                        .as_mut()
                        .map(|prompt| std::mem::take(&mut prompt.reader_aborts))
                        .unwrap_or_default();
                    let stopped = self
                        .direct_prompt
                        .as_mut()
                        .filter(|prompt| prompt.stopping())
                        .and_then(|prompt| prompt.stopped.take());
                    self.observe_direct_prompt(DirectEvidence::Started);
                    TurnBoundary::Started.publish(&mut step.events);
                    TurnBoundary::StartConfirmed.publish(&mut step.events);
                    if let Some(execution) = &mut self.execution {
                        execution.observe_start();
                    }
                    if let Some(stopped) = stopped {
                        self.stop_late_loop(&stopped, &mut step);
                    }
                } else if resumed && let Some(execution) = &mut self.execution {
                    execution.observe_resume();
                }
                step.events.push(self.activity_status());
            }
            "auto_compaction_start" => {
                if !self.activity.turn_started() {
                    self.reader_aborts.clear();
                    if let Some(prompt) = &mut self.direct_prompt {
                        prompt.reader_aborts.clear();
                    }
                }
                self.activity.set_compacting(true);
                step.events.push(self.activity_status());
            }
            "auto_compaction_end" => {
                self.activity.set_compacting(false);
                if !self.activity.is_busy()
                    && !self.queue_held
                    && !self.queued.is_empty()
                    && !self.has_pending_legacy_execution()
                {
                    self.reserve_queued_turn();
                }
                step = self.refresh();
                self.publish_compaction(&frame["result"], &mut step);
                if let Some(error) = frame["errorMessage"]
                    .as_str()
                    .filter(|error| frame["aborted"] != true && !error.trim().is_empty())
                {
                    self.sequence += 1;
                    step.events.push(Event::Item(deliveries::notice(
                        format!("notice:{}", self.sequence),
                        "Couldn't compact the context",
                        error.trim(),
                    )));
                }
                step.events.push(self.activity_status());
            }
            "agent_end" if agent_continues(&frame) => {
                // A model yield fixes the prompt's output even while the
                // conversation can resume. Maintenance pauses keep capturing.
                self.activity.continue_turn();
                if frame["yielded"] == true {
                    self.freeze_yielded_execution(&frame["messages"], &mut step);
                } else if self
                    .execution
                    .as_ref()
                    .and_then(Execution::observed_result)
                    .is_some_and(|result| result.session_settled)
                {
                    self.check_session_settlement(&mut step);
                }
                self.legacy_pause = frame.get("yielded").is_none();
                self.parent_abort
                    .take_if(|abort| matches!(abort, ParentAbort::AwaitingIdle { .. }));
                step.events.push(self.activity_status());
            }
            "agent_end" => {
                self.end_parent_turn(Some(&frame["messages"]), &mut step);
                step.writes = self.refresh().writes;
                step.events.push(self.activity_status());
            }
            "extension_ui_request" => return self.extension(&frame),
            "available_commands_update" => step.events.extend(self.command_catalog(&frame)),
            "session_settled"
                if self.activity.turn_started()
                    && (self.activity.paused()
                        || self.execution.as_ref().is_none_or(Execution::settled)) =>
            {
                self.check_session_settlement(&mut step);
            }
            "prompt_result" => {
                let request = text(&frame, "id");
                let invoked = frame["agentInvoked"].as_bool() != Some(false);
                let valid_result = matches!(
                    frame["status"].as_str(),
                    Some("completed" | "aborted" | "error")
                ) || (!invoked && frame["status"].is_null());
                if valid_result {
                    self.unresolved_legacy_slash
                        .take_if(|slash| slash.request == request);
                }
                if self.previous_session_request(request) {
                    self.observe_detached_receipt(request, &frame, &mut step);
                    return Ok(step);
                }
                let stopped = self
                    .direct_prompt
                    .as_ref()
                    .is_some_and(|prompt| prompt.id == request && prompt.stopped.is_some());
                let direct_stopped = self.direct_prompt_stopped(request);
                if !self
                    .execution
                    .as_ref()
                    .is_some_and(|run| run.request == request)
                {
                    execution_scope = None;
                }
                if valid_result {
                    if !invoked
                        && frame["status"] == "error"
                        && self
                            .interactive_prompts
                            .iter()
                            .any(|prompt| prompt.id == request)
                    {
                        self.report_prompt_failure(
                            request,
                            text(&frame["error"], "message"),
                            &mut step,
                        );
                    } else {
                        self.acknowledge_interactive_prompt(request, &mut step);
                        self.take_interactive_prompt(request);
                        if self.observe_direct_prompt(DirectEvidence::Resolved(request)) {
                            if !self.queued.is_empty() {
                                if direct_stopped
                                    || frame["status"] == "aborted"
                                    || (frame["status"] == "error"
                                        && blocks_omp_queue(text(&frame["error"], "message")))
                                {
                                    self.queue_held = true;
                                } else if !self.activity.is_busy() && !self.queue_held {
                                    self.reserve_queued_turn();
                                }
                            }
                            step.events.push(self.activity_status());
                        }
                    }
                }
                if let Some(execution) = self.execution.as_mut().filter(|execution| {
                    frame["id"].as_str() == Some(execution.request.as_str())
                        && execution.observed_result().is_none()
                }) {
                    use crate::notifications::Kind;
                    let outcome = match frame["status"].as_str() {
                        Some("completed") => Kind::Succeeded,
                        Some("aborted") => Kind::Cancelled,
                        Some("error") => Kind::Failed,
                        // No model ran. After a Stop, that is what it did.
                        None if !invoked && stopped => Kind::Cancelled,
                        None if !invoked => Kind::Succeeded,
                        _ => {
                            return Err(
                                "OMP completed an accepted prompt with an unknown outcome".into()
                            );
                        }
                    };
                    let reason = frame["error"]["message"].as_str();
                    let session_settled = frame["sessionSettled"] == true;
                    let discard = !invoked
                        || (execution.slash_receipt_pending
                            && (frame["agentInvoked"] != true
                                || !(execution.observing() || execution.settled())));
                    if !discard {
                        execution.confirm_slash_command(&mut step);
                    }
                    if discard {
                        execution_scope = None;
                        if let Some(message) = reason
                            .filter(|message| outcome == Kind::Failed && has_diagnostic(message))
                        {
                            execution_scope = Some(execution.run);
                            step.events.push(Event::Error {
                                message: message.into(),
                                fatal: false,
                            });
                            step.events.push(Event::Item(
                                AssistantError::with_key(
                                    format!("omp-prompt-error:{request}"),
                                    message.into(),
                                )
                                .into_item(),
                            ));
                        }
                        self.finish_uncaptured_execution(request, outcome, reason, &mut step);
                    } else if invoked && execution.defer_result(outcome, reason, session_settled) {
                        if session_settled && self.activity.paused() {
                            self.check_session_settlement(&mut step);
                        }
                    } else {
                        let mut check_settlement = false;
                        if let ExecutionPhase::Settled { error, yielded, .. } = &mut execution.phase
                        {
                            step.suppress_current_notification = error.stale
                                && !matches!(
                                    yielded,
                                    Some(PromptYield::EndedParent {
                                        failure_reported: false,
                                    })
                                );
                            if error.report(outcome, reason, Some(request), &mut step)
                                && outcome == Kind::Failed
                            {
                                // This exact result owns its fallback diagnostic
                                // and the assistant reason saved with the capture.
                                RunActivity::Scope.publish(execution.run, &mut step.events);
                            }
                            check_settlement = session_settled
                                && matches!(yielded, Some(PromptYield::ActiveParent));
                        } else if outcome == Kind::Failed && !execution.capturing() {
                            // Before an acknowledged start, the exact receipt supplies
                            // the reason for this run rather than the live turn error.
                            if let Some(message) = reason {
                                execution_scope = has_diagnostic(message).then_some(execution.run);
                                step.events.push(Event::Error {
                                    message: message.into(),
                                    fatal: false,
                                });
                                if has_diagnostic(message) {
                                    step.events.push(Event::Item(
                                        AssistantError::with_key(
                                            format!("omp-prompt-error:{request}"),
                                            message.into(),
                                        )
                                        .into_item(),
                                    ));
                                }
                            }
                        } else {
                            self.turn_error
                                .report(outcome, reason, Some(request), &mut step);
                        }
                        self.finish_execution(request, outcome, reason, &mut step);
                        if check_settlement {
                            self.check_session_settlement(&mut step);
                        }
                    }
                }
                if frame["agentInvoked"].as_bool() == Some(false) {
                    let refresh = self.refresh();
                    step.writes.extend(refresh.writes);
                    step.events.extend(refresh.events);
                }
            }
            _ => {}
        }
        if let Some(run) = execution_scope
            && matches!(
                text(&frame, "type"),
                "message_start" | "message_update" | "message_end" | "agent_end" | "prompt_result"
            )
        {
            RunActivity::Scope.publish(run, &mut step.events);
        }
        if step.events.contains(&Event::TurnSettled)
            && let Some(saved) = &mut self.saved_outcome
        {
            saved.settle();
        }
        Ok(step)
    }
}
