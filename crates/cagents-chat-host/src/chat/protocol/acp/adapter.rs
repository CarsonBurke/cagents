use super::*;

impl Acp {
    /// The reader's message as the agent takes it and the transcript shows it.
    pub(super) fn prompt(
        &mut self,
        text: &str,
        attachments: &[chat::Attachment],
    ) -> Result<prompt::Prompt, String> {
        let mut next = 0;
        let base = self.next_item;
        // What waits can come to share this message's frame.
        let (_, held) = self.held_for_agent();
        let prompt = prompt::build(
            text,
            attachments,
            self.images == Some(true),
            self.profile.max_image_bytes,
            super::super::file_references::MAX_INLINE_IMAGES.saturating_sub(held),
            &mut || {
                next += 1;
                format!("acp:{}", base + next)
            },
        )?;
        self.next_item += next;
        Ok(prompt)
    }

    pub(super) fn dispatch_command(&mut self, command: Command) -> Result<Step, String> {
        let label = self.profile.label;
        match command {
            Command::Prompt {
                text,
                attachments,
                mode,
            } => {
                if self.stage != Stage::Ready {
                    self.accepts_turn()?;
                }
                // A message written for a running turn that has just ended
                // starts the next one.
                let mode = match (&self.turn, mode) {
                    (None, _) => PromptMode::Send,
                    (Some(turn), PromptMode::Steer) if turn.phase == TurnPhase::Cancelling => {
                        return Err(format!(
                            "{label} is stopping this turn; send the message once it has stopped."
                        ));
                    }
                    (Some(_), PromptMode::Steer) if !self.profile.steers => {
                        return Err(format!(
                            "{label} cannot take a message mid-turn; queue it for the next turn."
                        ));
                    }
                    // Steered into a turn that answers a correlated run, it
                    // would change the reply the run's caller waits for; it
                    // waits for the next turn instead. So it does where the
                    // turn waits for an answer and would refuse it.
                    (Some(turn), PromptMode::Steer)
                        if turn.run.is_active() || self.awaits_answer() =>
                    {
                        PromptMode::Queue
                    }
                    (Some(_), mode) => mode,
                };
                if mode == PromptMode::Send {
                    self.accepts_turn()?;
                }
                let prompt = self.prompt(&text, &attachments)?;
                // Behind a command that left the queue held, this message
                // lets it go.
                let step = match mode {
                    // What a stop or a refusal held in the queue was written
                    // first, so it goes first, in the same prompt.
                    PromptMode::Send if self.queue.is_empty() => {
                        let mut step = Step::default();
                        self.begin_turn(prompt.blocks, prompt.items, &mut step);
                        step
                    }
                    // The new message shares the drafts' frame, and is held
                    // with them until it is written.
                    PromptMode::Send => {
                        let message =
                            self.waiting_message(text, attachments, prompt.blocks, prompt.items)?;
                        let mut queued = self.queue.take_all();
                        queued.push(message);
                        let mut step = Step::default();
                        self.begin_held_turn(queued, &mut step);
                        step
                    }
                    PromptMode::Queue => {
                        self.queue(text, attachments, prompt.blocks, prompt.items)?
                    }
                    PromptMode::Steer => {
                        let message =
                            self.waiting_message(text, attachments, prompt.blocks, prompt.items)?;
                        let mut step = Step::default();
                        // What the turn couldn't take earlier was written
                        // first, so it goes first, in the same prompt.
                        let mut messages = self.take_returned();
                        messages.push(message);
                        self.steer(messages, false, &mut step);
                        step
                    }
                };
                self.queue.clear_hold();
                Ok(step)
            }
            Command::Slash { command } => {
                let text = command.trim();
                let text = if text.starts_with('/') {
                    text.to_owned()
                } else {
                    format!("/{text}")
                };
                let id = self.item_id();
                // Only a message lets go of what a stop or a refusal held.
                let held = self.queue.hold_reason();
                let step = self.start_turn(
                    vec![json!({"type": "text", "text": text})],
                    vec![Item {
                        started_at: None,
                        id,
                        role: Role::User,
                        content: ItemContent::Text {
                            text,
                            thinking: false,
                            phase: chat::Phase::Final,
                        },
                        at: None,
                    }],
                )?;
                if let Some(turn) = &mut self.turn {
                    turn.command = true;
                }
                self.queue.set_hold(held);
                Ok(step)
            }
            Command::Compact if self.compacts() => self.command(Command::Slash {
                command: "/compact".into(),
            }),
            Command::Compact => Err(format!(
                "{label} does not offer a way to compact this conversation."
            )),
            Command::Interrupt => {
                let mut step = Step::default();
                let Some(turn) = &mut self.turn else {
                    return Ok(step);
                };
                let again = std::mem::replace(&mut turn.phase, TurnPhase::Cancelling)
                    == TurnPhase::Cancelling;
                // A cancel has no reply, so one the agent let pass shows only
                // in the turn going on: each Stop sends its own.
                step.writes.push(rpc::notification(
                    "session/cancel",
                    json!({"sessionId": self.session.as_deref().unwrap_or_default()}),
                ));
                if again {
                    // What was written since waits too.
                    self.send_after_stop(false, &mut step);
                    return Ok(step);
                }
                self.cancel_requests(
                    "Stopped before it was answered",
                    self.profile.cancel_stops_background,
                    &mut step,
                );
                self.clear_unshown_answer(&mut step.events);
                step.events.push(self.activity.status(chat::TURN_STOPPING));
                // A stop forgets what the agent has yet to read, so it waits
                // like the rest, and the reader can take it back.
                for steered in &mut self.steered {
                    steered.message.input.preview.delivery = chat::QueueDelivery::NextTurn;
                }
                if self.listed_steers().next().is_some() {
                    self.queue_changed(&mut step);
                }
                Ok(step)
            }
            Command::Answer {
                request_id,
                action,
                answers,
            } => {
                let permission = self
                    .permissions
                    .get(&request_id)
                    .ok_or("This request is no longer pending.")?;
                let (result, record) = match &permission.asks {
                    Asks::Approval(options) => {
                        let outcome = if options.iter().any(|(option, _)| *option == action) {
                            json!({"outcome": "selected", "optionId": action})
                        } else if action == "cancel" {
                            json!({"outcome": "cancelled"})
                        } else {
                            return Err(format!("{label} did not offer that choice."));
                        };
                        (json!({"outcome": outcome}), None)
                    }
                    Asks::Form { form, .. } => match (action.as_str(), form) {
                        ("accept", Some(form)) => {
                            let content = form.content(&answers)?;
                            let record = permission.asks.record(Outcome::Answered(&content));
                            (json!({"action": "accept", "content": content}), record)
                        }
                        ("decline" | "cancel", _) => (
                            json!({"action": action}),
                            permission
                                .asks
                                .record(Outcome::Unanswered("Skipped without answering")),
                        ),
                        _ => return Err(format!("{label} did not offer that choice.")),
                    },
                };
                let declined = self.answer_declines(&request_id, &action);
                let permission = self.permissions.remove(&request_id).unwrap();
                let mut step = Step::default();
                // A call refused is over, whether or not the agent says so.
                if declined && matches!(permission.asks, Asks::Approval(_)) {
                    self.declined(&permission.call, ToolStatus::Denied, &mut step.events);
                    self.settle_background_request(
                        &permission,
                        ToolStatus::Denied,
                        &mut step.events,
                    );
                }
                // The question goes with its card; its call keeps what was
                // asked and answered.
                if let Some(record) = record {
                    self.record(&permission, record, &mut step.events);
                }
                step.writes.push(rpc::result(&permission.rpc, result));
                step.events.push(Event::RequestResolved { id: request_id });
                self.released([permission], &mut step.events);
                if self.permissions.is_empty() {
                    step.events.push(Event::Waiting(false));
                }
                Ok(step)
            }
            Command::SetModel { model, reasoning } => {
                if self.stage != Stage::Ready {
                    return Err(format!("{label} is still starting its conversation."));
                }
                if !self.config.offers_model(&model) {
                    return Err(setting::not_offered(label, "model", &model));
                }
                if self.first_model_pending() {
                    return Err(format!("{label} is still applying the first model choice."));
                }
                if self.choosing_first_model() {
                    if !self.setting_in_flight
                        && self.confirm_current_first_selection(&model, reasoning.as_deref())
                    {
                        return Ok(Step::default());
                    }
                    self.first_model_deadline = Some(Instant::now() + FIRST_MODEL_SETTINGS_TIMEOUT);
                }
                self.settings.push_back(Setting::Model { model, reasoning });
                let mut step = Step::default();
                self.advance_settings(&mut step);
                Ok(step)
            }
            Command::SetPermissionMode { mode } => {
                // Refused below, it goes on in a mode the person chose to
                // leave.
                let may_edit = self.may_approve_files;
                if self.bypass && mode != BYPASS {
                    self.may_approve_files = false;
                }
                if self.stage != Stage::Ready {
                    return Err(format!("{label} is still starting its conversation."));
                }
                let mut step = Step::default();
                // Antigravity takes bypass only as a switch of its process:
                // crossing it starts the conversation again in a new one,
                // once the running one is idle. Muse has it as a mode.
                let own_bypass = self
                    .profile
                    .modes
                    .iter()
                    .any(|(_, meaning)| *meaning == BYPASS);
                if !own_bypass && (mode == BYPASS) != self.bypass {
                    if !self.restarts() {
                        return Err(if self.bypass {
                            format!(
                                "{label} was started to approve every action itself and can't be put back to asking. Start a new conversation to change that."
                            )
                        } else {
                            setting::not_offered(label, setting::MODE, &mode)
                        });
                    }
                    if mode != BYPASS
                        && !self
                            .profile
                            .modes
                            .iter()
                            .any(|(_, meaning)| *meaning == mode)
                    {
                        return Err(setting::not_offered(label, setting::MODE, &mode));
                    }
                    if mode != BYPASS {
                        self.save_awaited_mode(&mode)?;
                    }
                    self.may_approve_files = may_edit;
                    // The new process records Always proceed once it runs so.
                    self.restart_to = Some(mode);
                    if self.restart_waits() {
                        step.events.push(self.standing_status());
                    }
                    return Ok(step);
                }
                // Choosing the side the process is on withdraws a change
                // still waiting for the turn to end.
                let withdrawn = self.restart_to.take().is_some();
                if withdrawn {
                    step.events.push(self.standing_status());
                }
                self.chosen_mode = Some(mode.clone());
                if self.bypass {
                    self.save_antigravity_mode(BYPASS, &mut step);
                    // The conversation can have left the mode that goes with
                    // the switch, as `/plan` does; choosing again returns.
                    let own = crate::agent::antigravity::BYPASS_SESSION_MODE;
                    if self.config.offers_mode(own) && self.config.current_mode() != Some(own) {
                        self.settings.push_back(Setting::Mode(own.into()));
                        self.advance_settings(&mut step);
                    }
                    return Ok(step);
                }
                let own = self.profile.own_mode(&mode).to_owned();
                if !self.config.offers_mode(&own) {
                    return Err(setting::not_offered(label, setting::MODE, &mode));
                }
                self.settings.push_back(Setting::Mode(own));
                self.advance_settings(&mut step);
                Ok(step)
            }
            Command::Refresh => Ok(Step::default()),
            Command::DismissPermissionDenial { tool_use_id } => Ok(Step {
                events: vec![Event::PermissionDenialDismissed { tool_use_id }],
                ..Step::default()
            }),
            Command::LoadEarlier => Err(format!(
                "{label} loads a resumed conversation completely when it opens."
            )),
            // ACP has no request for a question beside the conversation.
            Command::SideQuestion(_) => Err(format!("{label} doesn't support side questions.")),
            Command::RevisePlan { .. } => Err(crate::chat::NO_PLAN.into()),
            Command::StopScheduled(_)
            | Command::RunMissed(_)
            | Command::ShowSchedule(_)
            | Command::RunScheduled { .. } => Err(crate::chat::SCHEDULE_UNOWNED.into()),
            Command::LoadLater => Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => {
                Err("History positions are served by the transcript cache".into())
            }
            Command::ReadTextCopy { .. } => {
                Err("Text copies are served by the transcript cache".into())
            }
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } => {
                Err("File changes are served by the transcript cache".into())
            }
            Command::ResumeAfterLogin { .. } if !self.profile.rereads_sign_in => Err(format!(
                "Signing in again is not yet available for {label} chats."
            )),
            Command::ResumeAfterLogin { failure, expected } => {
                if self.stage != Stage::Ready || self.activity.is_busy() {
                    return Err("Finish the active turn before resuming".into());
                }
                if !failure.starts_with(SIGN_IN_PREFIX) {
                    return Err("This conversation has no recognized sign-in failure".into());
                }
                if chat::sign_in_needs_update(self.profile.provider, &failure) {
                    return Err(format!("Update {label} before resuming this conversation"));
                }
                if self.login_version().is_none() {
                    return Err(format!("The running {label} version could not be verified"));
                }
                if expected.is_some_and(|identity| {
                    identity.email.is_some()
                        || identity.organization.is_some()
                        || identity.disputed_by.is_some()
                }) {
                    return Err(format!(
                        "{label} does not report which login opened its session"
                    ));
                }
                // The runtime checks the exact launch account before clearing the failure.
                Ok(Step::default())
            }
            Command::StopSubagent { .. } => Err(format!("{label} cannot stop a single subagent.")),
            Command::SetFastMode { .. } => Err(format!("{label} has no fast mode.")),
            Command::SetInterruptMode { .. } => Err(format!("{label} stops a turn only one way.")),
            Command::RemoveQueued { id } => {
                // Queued by an earlier process of the agent, it went with it.
                if !self.queue.owns_id(&id) {
                    return Err(format!("That message is no longer queued with {label}."));
                }
                let mut step = Step::default();
                let removed_queued = self.queue.remove(&id).is_some();
                // A turn being stopped gives up what it has yet to read.
                let stopping = self
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.phase == TurnPhase::Cancelling);
                let withdrawn = self
                    .steered
                    .iter_mut()
                    .filter(|steered| stopping && !steered.courier && !steered.withdrawn)
                    .find(|steered| steered.message.input.preview.id == id);
                let removed = removed_queued || withdrawn.is_some();
                if let Some(steered) = withdrawn {
                    steered.withdrawn = true;
                }
                // One already sent has left the queue without being removed.
                step.events
                    .push(Event::QueueRemoval(chat::QueueRemoval { id, removed }));
                self.queue_changed(&mut step);
                Ok(step)
            }
            Command::SendQueuedNow => {
                let mut step = Step::default();
                match &self.turn {
                    // Held by a stop or a refusal, what is queued starts a
                    // turn of its own.
                    None => {
                        self.accepts_turn()?;
                        if !self.queue.is_empty() {
                            let queued = self.queue.take_all();
                            self.begin_held_turn(queued, &mut step);
                        }
                    }
                    Some(turn) if turn.phase == TurnPhase::Cancelling => {
                        return Err(format!(
                            "{label} is stopping this turn; send them once it has stopped."
                        ));
                    }
                    Some(_) if !self.profile.steers => {
                        return Err(format!("{label} cannot take a message mid-turn."));
                    }
                    Some(turn) if turn.run.is_active() => {
                        return Err(RUN_TURN_REFUSAL.into());
                    }
                    Some(_) if self.awaits_answer() => {
                        return Err(format!(
                            "{label} is waiting for an answer and takes no message until it has one."
                        ));
                    }
                    Some(_) => {
                        if !self.queue.is_empty() {
                            let queued = self.queue.take_all();
                            self.steer(queued, false, &mut step);
                        }
                    }
                }
                Ok(step)
            }
            Command::StartQueued { id } => {
                if self
                    .steered
                    .iter()
                    .any(|steered| steered.message.input.preview.id == id)
                {
                    if self
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.phase == TurnPhase::Cancelling)
                    {
                        return Err(format!(
                            "{label} is stopping this turn; send the message once it has stopped."
                        ));
                    }
                    return Err(format!(
                        "{label} already has that message; it reads it at its next step."
                    ));
                }
                if !self.queue.contains_id(&id) {
                    return Err(format!("That message is no longer queued with {label}."));
                }
                let between = self.turn.is_none();
                if between {
                    self.accepts_turn()?;
                }
                let mut step = Step::default();
                let queued = self.queue.remove(&id).expect("checked present");
                if between {
                    // Between turns, as a stop or a refusal leaves them, it
                    // starts the next turn, and the rest follow it.
                    self.begin_held_turn(vec![queued], &mut step);
                } else {
                    // During one, it goes first when the turn ends, though
                    // the turn is a command that left the queue held.
                    self.queue.clear_hold();
                    self.queue.push_front(queued);
                    self.queue_changed(&mut step);
                }
                Ok(step)
            }
            Command::ListBranches | Command::Branch { .. } => {
                Err(format!("{label} cannot branch a conversation."))
            }
            Command::RefreshPermissions | Command::UpdatePermissionSettings { .. } => {
                Err("Permission rule settings are available for Claude sessions".into())
            }
        }
    }

    pub(super) fn login_version(&self) -> Option<&str> {
        self.profile.rereads_sign_in.then_some(())?;
        self.agent_version.as_deref()
    }

    pub(super) fn stopped_policy(&self) -> Option<antigravity::StartupPermissionPolicy> {
        let mut policy = self.antigravity_startup_policy.clone()?;
        if let Some(mode) = self.antigravity_authorized_mode.as_ref() {
            if !self.bypass
                && self
                    .config
                    .current_mode()
                    .map(|mode| self.shown_mode(mode))
                    .as_ref()
                    != Some(mode)
            {
                return None;
            }
            policy.mode.clone_from(mode);
        }
        Some(policy)
    }
}

impl Adapter for Acp {
    fn provider(&self) -> Option<crate::agent::Provider> {
        Some(self.profile.provider)
    }

    fn project_is_on(&mut self) {
        self.may_approve_files = true;
    }
    fn expendable_write(&self, frame: &Value) -> bool {
        frame["method"] == "session/list"
            && frame["id"]
                .as_u64()
                .and_then(|id| self.pending.get(&id))
                .is_some_and(|request| matches!(request, Pending::ListTitle { .. }))
    }

    fn provider_metadata(&self) -> super::super::ProviderMetadata {
        super::super::ProviderMetadata::Acp {
            transcript_home: self
                .antigravity_records
                .as_ref()
                .map(|records| records.pinned_home()),
            startup_policy: self.antigravity_startup_policy.clone(),
            login_version: self.login_version().map(str::to_owned),
            prepared: self.startup.clone().map(|startup| Prepared {
                startup,
                policy: self.antigravity_startup_policy.clone(),
                prefer_loaded_model: self.prefer_loaded_model,
            }),
        }
    }

    fn stopped_continuity(&self) -> super::super::StoppedContinuity {
        self.stopped_policy().map_or(
            super::super::StoppedContinuity::None,
            super::super::StoppedContinuity::Antigravity,
        )
    }

    fn permission_mode_settled(&self) -> bool {
        self.was_ready && !self.mode_pending()
    }

    fn delegation_restrictions(
        &self,
        _process: &ProcessSpec,
    ) -> Vec<crate::agent_execution::permission::Restriction> {
        self.restrictions().to_vec()
    }

    fn place_private_files(&mut self, arguments: &mut Vec<String>) -> Result<(), String> {
        arguments.extend(self.place_permission_settings()?);
        Ok(())
    }

    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        // ACP's queue lives here. A successor prompt cannot reach the
        // provider before this actor processes the current turn's result.
        self.command(Command::Interrupt)
    }

    fn timer_pending(&self) -> bool {
        self.timers.pending(std::time::Instant::now())
    }

    fn queued_turn_pending(&self) -> bool {
        self.queue.is_reserved()
    }

    fn defer_queued_turn(&mut self) {
        debug_assert!(self.queued_turn_pending());
        self.queue.defer();
        self.activity.set_reserved(false);
    }

    fn login_recovered(&mut self) {
        let can_start = self.turn.is_none() && self.accepts_turn().is_ok();
        if self
            .queue
            .login_recovered(self.profile.rereads_sign_in, can_start)
        {
            self.activity.set_reserved(true);
        }
    }

    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        if !self.queued_turn_pending() || self.queue.is_empty() {
            return Err("ACP has no reserved queued turn to prepare".into());
        }
        // Only this transition can consume the queue's admission reservation.
        self.check_turn_admission(self.activity.turn_is_busy())?;
        let queued = self.queue.take_all();
        self.queue.defer();

        let mut step = Step::default();
        self.begin_held_turn(queued, &mut step);
        self.refresh_title(MAX_TURN_TITLE_LIST_PAGES, &mut step);
        Ok(step)
    }

    fn queued_turn_written(&mut self, request: u64) {
        self.queue.mark_written(request);
        for steered in &mut self.steered {
            if steered.request == request {
                steered.written = true;
            }
        }
    }

    fn unread_prompts(&self) -> chat::UnreadPrompts {
        // Its queue lists those too.
        chat::UnreadPrompts::Known(Vec::new())
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        // What the agent had yet to read went with it, held as a stop would
        // leave it.
        Some(
            self.queue
                .recovery_queue(self.listed_steers().map(|steered| chat::QueuedMessage {
                    delivery: chat::QueueDelivery::NextTurn,
                    ..steered.message.input.recovery()
                })),
        )
    }

    fn initialize(&mut self) -> Result<Step, String> {
        let (_, frame) = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                // The agent works with its own tools; it asks cagents only
                // to approve what its permission mode leaves to the reader.
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    // Without forms, Antigravity 1.5.20 writes its questions
                    // into the chat as numbered prose and ends the turn.
                    "elicitation": {"form": {}},
                },
                "clientInfo": {
                    "name": "cagents",
                    "title": "cagents",
                    "version": crate::build_version::PRODUCT,
                },
            }),
            Pending::Initialize,
        );
        Ok(Step {
            writes: vec![frame],
            events: vec![
                self.activity.status("Starting"),
                // A new process starts with nothing queued: what an earlier
                // one held went with it.
                Event::QueueChanged(Vec::new()),
            ],
            ..Step::default()
        })
    }

    fn initialization_pending(&self) -> bool {
        !matches!(self.stage, Stage::Ready | Stage::Failed)
    }

    fn first_model_pending(&self) -> bool {
        self.first_model_deadline.is_some()
    }

    fn metadata_wake(&self) -> Option<MetadataWake> {
        self.first_model_deadline.map(MetadataWake::retry)
    }

    fn refresh_metadata(&mut self) -> Option<Step> {
        self.first_model_deadline
            .filter(|at| *at <= Instant::now())?;
        let mut step = Step::default();
        // A late reply could apply the settings after a prompt. Retire the
        // session so the draft can retry with a fresh one.
        self.fail_settings(
            format!(
                "{} did not confirm the first message's model settings in time.",
                self.profile.label
            ),
            &mut step,
        );
        Some(step)
    }

    fn can_reopen_after_idle_retirement(&self) -> bool {
        // One that bypasses permissions is opened again in the mode that goes
        // with the switch, so it has to have said that it is in that one.
        let keeps_mode = !self.bypass
            || self
                .config
                .current_mode()
                .is_some_and(|mode| mode == crate::agent::antigravity::BYPASS_SESSION_MODE);
        let keeps_rules = !self.bypass
            || self
                .permission_settings
                .as_ref()
                .is_some_and(|settings| settings.complete);
        self.load_session && keeps_mode && keeps_rules && self.stopped_policy().is_some()
    }

    fn control_pending(&self) -> bool {
        self.setting_in_flight
            || !self.settings.is_empty()
            || self.restart_to.is_some()
            || self.reply_pending()
    }

    fn mode_pending(&self) -> bool {
        self.restart_to.is_some()
            || self
                .settings
                .iter()
                .any(|setting| matches!(setting, Setting::Mode(_)))
            || self.pending.values().any(|pending| {
                matches!(
                    pending,
                    Pending::Setting {
                        setting: Setting::Mode(_),
                        ..
                    }
                )
            })
    }

    fn settle_mode_at_exit(&mut self) -> Vec<Event> {
        let Some(next) = self.mode_ahead() else {
            return Vec::new();
        };
        // One that asks was saved as it was chosen, so the conversation reopens
        // in it. Always proceed isn't until a process runs so.
        (next != BYPASS)
            .then(|| Event::PermissionMode(Some(next.to_owned())))
            .into_iter()
            .chain([Event::NextPermissionMode(None)])
            .collect()
    }

    fn outcome_pending(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.phase == TurnPhase::Cancelling)
    }

    fn observation_deadline(&self) -> Option<Instant> {
        let tell = self
            .turn
            .as_ref()
            .and_then(|turn| match turn.unshown_answer {
                Some(UnshownAnswer::TellAt(at)) => Some(at),
                _ => None,
            });
        [self.subagents.next_look(), tell]
            .into_iter()
            .flatten()
            .min()
    }

    fn observe(&mut self, now: Instant) -> Option<Step> {
        let mut events = self.subagents.look(now, self.session.as_deref());
        if !events.is_empty() {
            // The last subagent at work may have finished, leaving the turn
            // waiting only on background commands.
            self.awaits_background(&mut events);
            self.publish_background(&mut events);
        }
        if let Some(turn) = &mut self.turn
            && matches!(turn.unshown_answer, Some(UnshownAnswer::TellAt(at)) if at <= now)
        {
            turn.unshown_answer = Some(UnshownAnswer::Told);
            events.push(Event::Waiting(true));
        }
        (!events.is_empty()).then(|| Step {
            events,
            ..Step::default()
        })
    }

    fn answer_declines(&self, request_id: &str, action: &str) -> bool {
        // The same reading of the action as answering it: an offered option
        // by its kind, and otherwise the request cancelled.
        self.permissions
            .get(request_id)
            .is_some_and(|permission| match &permission.asks {
                Asks::Approval(options) => {
                    match options.iter().find(|(option, _)| option == action) {
                        Some((_, kind)) => kind.starts_with("reject"),
                        None => action == "cancel",
                    }
                }
                // Skipping a form refuses nothing the agent would do; it
                // goes on without the answers.
                Asks::Form { .. } => matches!(action, "decline" | "cancel"),
            })
    }

    fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
        match &self.permissions.get(request_id)?.asks {
            // Remembered from now on or not, by the option's kind; one of a
            // kind the protocol doesn't have says neither.
            Asks::Approval(options) => {
                let (_, kind) = options.iter().find(|(option, _)| option == action)?;
                match kind.as_str() {
                    "allow_once" | "reject_once" => Some(false),
                    "allow_always" | "reject_always" => Some(true),
                    _ => None,
                }
            }
            // One that can't be shown can only be skipped.
            Asks::Form { form, .. } => {
                (action == "decline" || (action == "accept" && form.is_some())).then_some(false)
            }
        }
    }

    fn only_a_person_answers(&self, request: &crate::chat::Request) -> Option<bool> {
        for choice in &request.actions {
            match &self.permissions.get(&request.id)?.asks {
                // An option of a kind that isn't known takes nothing from
                // one beside it that is.
                Asks::Approval(options) => {
                    options.iter().find(|(option, _)| *option == choice.id)?;
                }
                Asks::Form { .. } => {
                    self.answer_lasts(&request.id, &choice.id)?;
                }
            }
        }
        Some(false)
    }

    fn plain_answer(
        &self,
        request: &crate::chat::Request,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        use crate::chat::PlainAnswer;
        // An agent's option IDs are its own; their kinds say what they give.
        let permission = self.permissions.get(&request.id)?;
        let reading = match &permission.asks {
            Asks::Approval(options) => {
                let (_, kind) = options.iter().find(|(option, _)| option == action)?;
                match kind.as_str() {
                    "allow_once" => PlainAnswer::Allow,
                    "reject_once" => PlainAnswer::Refuse,
                    _ => return None,
                }
            }
            Asks::Form { .. } => match action {
                "accept" => PlainAnswer::Allow,
                "decline" => PlainAnswer::Refuse,
                _ => return None,
            },
        };
        request.answers_alone(action).then_some(reading)
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        run_execution::admit_run(
            self.profile.label,
            &command,
            self.activity.is_busy() || self.turn.as_ref().is_some_and(|turn| turn.run.is_active()),
            !self.queue.is_empty(),
        )?;
        self.require_first_run_mode()?;
        let mut step = self.command(command)?;
        let turn = self
            .turn
            .as_mut()
            .ok_or("The prompt did not start a turn")?;
        turn.run.start(run, ());
        run_execution::publish_started(run, turn.key.clone(), &mut step.events);
        // While it answers the run, the turn takes nothing steered into it.
        step.events.push(self.capabilities());
        Ok(step)
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        let waited = self.restart_to.clone();
        let mut step = match self.dispatch_command(command) {
            // A mode the agent doesn't offer withdraws the one that waited all
            // the same, which a refusal alone wouldn't say.
            Err(message) if self.restart_to != waited => Step {
                events: vec![
                    self.standing_status(),
                    Event::Error {
                        message,
                        fatal: false,
                    },
                ],
                ..Step::default()
            },
            dispatched => dispatched?,
        };
        if self.restart_to != waited {
            step.events
                .push(Event::NextPermissionMode(self.restart_to.clone()));
        }
        self.publish_awaiting(&mut step);
        self.annotate_restart(&mut step);
        Ok(step)
    }

    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        if let Some(id) = self
            .turn
            .as_ref()
            .and_then(|turn| turn.requests.first().copied())
        {
            self.compaction.request(id);
        } else {
            self.compaction.reset();
        }
        Ok(step)
    }

    fn compaction_pending(&self) -> bool {
        self.compaction.pending()
    }

    /// A steer starts a `session/prompt` the agent answers in the running
    /// turn, once the agent has taken that turn up. A turn being stopped, or
    /// running a slash command such as `/compact`, takes none.
    /// It waits for the agent to read it, or to let it go, before the
    /// courier counts it delivered, and the turn takes one at a time.
    fn courier_steers(&self) -> bool {
        self.profile.steers
            && self.activity.turn_started()
            && !self.awaits_answer()
            && self.turn.as_ref().is_some_and(|turn| {
                turn.phase != TurnPhase::Cancelling
                    && !turn.command
                    && self.courier.can_steer(Some(&turn.first_request))
            })
    }

    fn takes_courier_steers(&self) -> bool {
        self.profile.steers
    }

    fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
        let Command::Prompt {
            text,
            attachments,
            mode: PromptMode::Steer,
        } = command
        else {
            return Err("The courier steers only a prompt".into());
        };
        let label = self.profile.label;
        if !self.courier_steers() {
            return Err(format!("{label} is not taking messages into this turn"));
        }
        let prompt = self.prompt(&text, &attachments)?;
        let message = self.message(text, attachments, prompt.blocks, prompt.items);
        let mut step = Step::default();
        self.steer(vec![message], true, &mut step);
        Ok(step)
    }

    /// Until the agent reads the message, or lets it go unread.
    fn courier_steer_pending(&self) -> bool {
        self.courier.is_in_flight()
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), crate::chat::runtime::Rejection>> {
        self.courier.take_outcome()
    }

    /// An agent that exits forgets what it had yet to read, and showed
    /// each response that began.
    fn courier_steer_unrun_at_close(&self) -> bool {
        self.courier.unrun_at_close()
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let mut step = Step::default();
        let run = self
            .turn
            .as_ref()
            .and_then(|turn| turn.run.run_id())
            .filter(|_| self.replay.is_none());
        let mut scoped = false;
        match rpc::classify(&frame) {
            rpc::Frame::Request { id, method, params } => match method {
                "session/request_permission"
                    if self.session.is_some()
                        && params["sessionId"].as_str() == self.session.as_deref() =>
                {
                    scoped = true;
                    self.permission(id, params, &mut step);
                }
                "elicitation/create"
                    if self.session.is_some()
                        && params["sessionId"].as_str() == self.session.as_deref() =>
                {
                    scoped = true;
                    self.elicitation(id, params, &mut step);
                }
                "session/request_permission" | "elicitation/create" => step.writes.push(
                    rpc::error(id, rpc::INVALID_PARAMS, "cagents has no such session"),
                ),
                // Files and terminals were not offered, and anything newer
                // is not known; the agent hears so rather than waiting.
                _ => step.writes.push(rpc::error(
                    id,
                    rpc::METHOD_NOT_FOUND,
                    &format!("cagents does not provide {method}"),
                )),
            },
            rpc::Frame::Notification {
                method: "session/update",
                params,
            } if self.session.is_some()
                && params["sessionId"].as_str() == self.session.as_deref() =>
            {
                scoped = true;
                self.update(params, &mut step);
            }
            rpc::Frame::Notification {
                method: "$/cancel_request",
                params,
            } => self.withdrawn(&params["requestId"], &mut step),
            rpc::Frame::Notification { .. } | rpc::Frame::Other => {}
            rpc::Frame::Response { id: None, .. } => {}
            rpc::Frame::Response {
                id: Some(id),
                outcome,
            } => {
                scoped = self
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.requests.contains(&id));
                self.respond(id, outcome, &mut step);
            }
        }
        if scoped && let Some(run) = run {
            run_execution::publish_scope(run, &mut step.events);
        }
        self.publish_background(&mut step.events);
        self.publish_awaiting(&mut step);
        self.annotate_restart(&mut step);
        Ok(step)
    }

    fn take_restart(&mut self) -> Option<Result<super::super::ProviderRestart, String>> {
        if self.restart_to.is_none() || self.restart_waits() {
            return None;
        }
        let target = self.restart_to.take()?;
        // The process goes on in its mode, whichever step of this failed.
        let restarted = self.restarted(&target).map_err(|why| {
            if permission::is_reported(&why) {
                why
            } else {
                permission::mode_not_changed(&why)
            }
        });
        if restarted.is_err() {
            // It goes on in a mode the person chose to leave.
            self.may_approve_files = false;
        }
        if restarted.is_err() && !self.queue.is_empty() && !self.queue.is_held() {
            // The turn this change waited on held the queue back for it.
            self.activity.set_reserved(true);
            self.queue.reserve_next();
        }
        Some(restarted)
    }
}
