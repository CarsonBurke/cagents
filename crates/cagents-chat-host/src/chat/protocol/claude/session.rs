use super::*;

impl Claude {
    pub(super) fn warn_unknown(&mut self, kind: &str, name: &str) {
        // Provider-controlled names cannot grow the rate-limit map forever.
        let key = format!(
            "{kind}:{}",
            super::super::diagnostic_preview(name.as_bytes(), 128)
        );
        if self.unknown_frames.len() < 64 && self.unknown_frames.insert(key.clone()) {
            tracing::warn!(frame_type = %key, "Skipping unknown Claude protocol frame");
        }
    }

    /// Replayed history comes from before this process started, so a step
    /// it leaves running ended with an earlier process, such as one the
    /// system stopped. A background agent stays running: another process on
    /// this conversation may still be running it. A read-only view shows the
    /// history as it is.
    pub(super) fn stop_earlier_steps(&self, items: &mut [Item]) {
        if self.history_only {
            return;
        }
        for item in items {
            if !self.background_agents.contains(&item.id)
                && let Some(status) = item.content.status_mut()
                && *status == ToolStatus::Running
            {
                *status = ToolStatus::Stopped;
            }
        }
    }

    pub(super) fn remember_failure_receipt(&mut self, receipt: Option<[u8; 32]>) {
        if let Some(receipt) = receipt {
            self.failure_receipts.push_back(receipt);
            if self.failure_receipts.len() > MAX_TOOLS {
                self.failure_receipts.pop_front();
            }
        }
    }

    pub(super) fn observe_title(&mut self, step: &mut Step) {
        if let Some(id) = &self.session_id
            && let Some(titles) = &mut self.titles
            && let Some(title) = titles.update(id)
        {
            step.events.push(Event::Session {
                id: id.clone(),
                title: Some(title),
            });
        }
        if let Some(title) = self
            .history
            .as_mut()
            .and_then(|history| history.opening_title.take())
        {
            step.events.push(Event::OpeningTitle(title));
        }
    }

    pub(super) fn control(&mut self, mut request: Value) -> Result<Step, String> {
        if self.controls.len() >= MAX_PENDING {
            return Err("Too many pending Claude control operations".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.controls.insert(id.clone(), request.clone());
        let wire = request
            .as_object_mut()
            .ok_or("Malformed native Claude control operation")?;
        wire.remove("_cagents_reasoning");
        wire.remove("_cagents_turn");
        wire.remove("_cagents_permissions");
        wire.remove("_cagents_permission_update");
        wire.remove("_cagents_deferred_update");
        wire.remove("_cagents_automatic");
        wire.remove("_cagents_side");
        wire.remove("_cagents_restore_setting");
        Ok(Step {
            writes: vec![json!({"type":"control_request","request_id":id,"request":request})],
            ..Step::default()
        })
    }

    /// Whether a permission settings read or change is still waiting on
    /// Claude. One unanswered past [`PERMISSION_READ_GRACE`] is retired, so a
    /// lost reply cannot hold the settings back for good; should it come
    /// after all, its request is no longer known and it is passed over.
    /// A change the retired request carried is reported as unconfirmed in
    /// `step`, rather than dropped unsaid.
    pub(super) fn asking_permissions(&mut self, step: &mut Step) -> bool {
        if !self.controls.values().any(permission_control) {
            return false;
        }
        if self
            .permissions_asked
            .is_some_and(|at| at.elapsed() < PERMISSION_READ_GRACE)
        {
            return true;
        }
        let mut changed = false;
        self.controls.retain(|_, request| {
            let retired = permission_control(request);
            changed |= retired
                && (request.get("_cagents_permission_update").is_some()
                    || request.get("_cagents_deferred_update").is_some());
            !retired
        });
        if changed {
            step.events.push(Event::Error {
                message: "Claude didn't confirm the permission settings change; the panel shows the settings it reports now".into(),
                fatal: false,
            });
        }
        self.permissions_asked = None;
        false
    }

    pub(super) fn ask_permissions(&mut self, request: Value) -> Result<Step, String> {
        let step = self.control(request)?;
        self.permissions_asked = Some(Instant::now());
        Ok(step)
    }

    pub(super) fn restore_next_setting(&mut self, step: &mut Step) -> Result<(), String> {
        if let Some(mut request) = self.restore_settings.pop_front() {
            request["_cagents_restore_setting"] = json!(true);
            step.writes.extend(self.control(request)?.writes);
        } else {
            self.ready = true;
            step.events.push(Event::Ready(true));
            if self.resumed {
                // The initialize reply proves --resume loaded this exact
                // conversation. Publish it after restoring its settings.
                if let Some(id) = &self.session_id {
                    step.events.push(Event::Session {
                        id: id.clone(),
                        title: None,
                    });
                }
                self.observe_title(step);
            } else {
                step.events.push(Event::OpeningHistoryComplete);
            }
        }
        Ok(())
    }
    /// Ask `/btw` the way the CLI does: a control request beside the
    /// conversation, which Claude answers without tools, from the
    /// conversation's cached context, even during a turn.
    pub(super) fn side_question(&mut self, question: chat::SideQuestion) -> Result<Step, String> {
        if !self.side_questions {
            return Err(chat::SideQuestion::unavailable(
                crate::agent::Provider::Claude,
            ));
        }
        question.validate()?;
        let history: Vec<Value> = question
            .history
            .iter()
            .map(|exchange| json!({"question": exchange.question, "response": exchange.answer}))
            .collect();
        let mut request = json!({
            "subtype": "side_question",
            "question": question.question,
            "_cagents_side": question.id,
        });
        if !history.is_empty() {
            request["history"] = Value::Array(history);
        }
        self.control(request)
    }
    pub(super) fn observe_context_model(&mut self, model: &str, step: &mut Step) {
        if model.is_empty() || model == "<synthetic>" {
            return;
        }
        let model = self.resolved.get(model).map_or(model, String::as_str);
        let previous = self.context_model.as_deref().or(self.running.as_deref());
        if previous.map_or(
            self.usage.context_limit != 0 || self.usage.compact_limit.is_some(),
            |previous| previous != model,
        ) {
            self.context_usage_stale = true;
            self.context_result_window = None;
            self.usage.context_limit = 0;
            self.usage.compact_limit = None;
            step.events.push(Event::ContextBudgetInvalidated);
        }
        if self.context_model.as_deref() != Some(model) {
            self.context_model = Some(model.to_owned());
        }
    }

    /// Claude's own account of the context: `get_context_usage`'s answer, or
    /// the structured twin of a `/context` report.
    ///
    /// Its `maxTokens` is the auto-compaction window while auto-compaction is
    /// on, as Claude Code resolved it from its settings at every level,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, `/autocompact` and the model, and
    /// the model's whole window while it is off. Compaction starts at
    /// `autoCompactThreshold`, short of that window by the room the reply
    /// and a margin need, so that is the budget where it is reported. The
    /// whole window itself comes from each turn's result, which names the
    /// model's.
    pub(super) fn context_report(&mut self, report: &Value) {
        if self.context_model.is_none()
            && let Some(model) = report["model"].as_str().filter(|model| !model.is_empty())
        {
            self.context_model = Some(
                self.resolved
                    .get(model)
                    .map_or(model, String::as_str)
                    .into(),
            );
        }
        if let Some(tokens) = report["totalTokens"].as_u64() {
            self.usage.context_tokens = tokens;
        }
        let Some(window) = report["maxTokens"].as_u64().filter(|window| *window > 0) else {
            return;
        };
        match report["isAutoCompactEnabled"].as_bool() {
            Some(true) => {
                self.usage.compact_limit = Some(
                    report["autoCompactThreshold"]
                        .as_u64()
                        .filter(|threshold| (1..=window).contains(threshold))
                        .unwrap_or(window),
                )
            }
            Some(false) => {
                self.usage.compact_limit = None;
                self.usage.context_limit = window;
            }
            // A CLI that does not say leaves the window it reports.
            None => self.usage.context_limit = window,
        }
    }

    pub(super) fn fast_mode_metadata(&mut self, data: &Value, step: &mut Step) {
        if let Some(state) = data["fast_mode_state"]
            .as_str()
            .and_then(|state| match state {
                "off" => Some(chat::FastModeState::Off),
                "on" => Some(chat::FastModeState::On),
                "cooldown" => Some(chat::FastModeState::Cooldown),
                _ => None,
            })
        {
            let value = chat::FastMode {
                state,
                disabled_reason: data["fast_mode_disabled_reason"]
                    .as_str()
                    .map(str::to_owned),
            };
            if self.fast_mode.as_ref() != Some(&value) {
                self.fast_mode = Some(value.clone());
                step.events.push(Event::FastMode(value));
                step.events.push(Event::Capabilities(self.capabilities()));
            }
        }
    }
    pub(super) fn capabilities(&self) -> Capabilities {
        Capabilities {
            steer: self.async_input,
            queue: self.async_input,
            queue_remove: self.async_input,
            attachments: true,
            compact: self.commands.iter().any(|c| c.name == "compact"),
            model_selection: !self.models.is_empty(),
            reasoning_selection: self.models.iter().any(|m| !m.reasoning.is_empty()),
            fast_mode: self
                .fast_mode
                .as_ref()
                .is_some_and(chat::FastMode::changeable),
            permission_modes: MODES.iter().map(|s| (*s).into()).collect(),
            skill_reach: SkillReach::Leading,
            stop_subagent: true,
            // Headless Claude Code's interrupt aborts the controller its
            // background agents run under, so it stops them with the turn.
            interrupt_stops_background: true,
            send_queued_now: self.async_input && self.send_now_advertised,
            side_questions: self.side_questions,
            stops_schedule: self.owned_schedule,
            ..Capabilities::default()
        }
    }
    pub(super) fn set_send_now(&mut self, state: Option<chat::SendNow>, step: &mut Step) {
        if self.send_now != state {
            self.send_now = state;
            step.events.push(Event::SendNow(state));
        }
    }
    /// The person's Send now: hand everything queued to the running turn.
    pub(super) fn request_send_now(&mut self) -> Result<Step, String> {
        if !self.async_input || !self.send_now_advertised {
            return Err("This Claude version cannot take queued messages early".into());
        }
        let mut step = Step::default();
        if self.send_now.is_some_and(chat::SendNow::in_flight) {
            return Ok(step);
        }
        if self.queued.is_empty() {
            self.set_send_now(None, &mut step);
            return Ok(step);
        }
        self.send_now_request = None;
        self.set_send_now(Some(chat::SendNow::Requested), &mut step);
        self.release_send_now(&mut step);
        Ok(step)
    }
    /// Writes the requested Send now once Claude Code counts every queued
    /// message as waiting: a request naming one it is still admitting would
    /// find nothing to send.
    pub(super) fn release_send_now(&mut self, step: &mut Step) {
        if self.send_now != Some(chat::SendNow::Requested) || self.send_now_request.is_some() {
            return;
        }
        let admitted = self.queued.iter().all(|message| {
            self.submissions
                .get(&message.id)
                .is_none_or(|submission| submission.admitted)
        });
        if !admitted {
            return;
        }
        // A message on its way back to the composer is not sent.
        let messages: Vec<String> = self
            .queued
            .iter()
            .map(|message| message.id.clone())
            .filter(|id| !self.taking_back(id))
            .collect();
        // Once the request acts, everything queued goes with the message it
        // names, so it names the first to be delivered: messages for the
        // next step wait ahead of those for the turn's end.
        let Some(first) = messages.first().cloned() else {
            self.set_send_now(None, step);
            return;
        };
        match self.control(json!({"subtype":"interrupt", "send_now":true, "message_uuid":first})) {
            Ok(request) => {
                self.send_now_request = Some(SendNowRequest {
                    id: string(&request.writes[0], "request_id").into(),
                    messages,
                });
                step.writes.extend(request.writes);
            }
            Err(message) => {
                self.set_send_now(None, step);
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
        }
    }
    /// Whether the queued message `id` has been asked back and not yet left.
    pub(super) fn taking_back(&self, id: &str) -> bool {
        self.controls.values().any(|request| {
            request["subtype"] == "cancel_async_message" && request["message_uuid"] == id
        })
    }
    /// The queue has changed under the request: it is over once the messages
    /// it was for have left, and a held request may now be written.
    pub(super) fn settle_send_now(&mut self, step: &mut Step) {
        let done = match &self.send_now_request {
            // A refusal answered for what was waiting then, not for what
            // waits now.
            Some(request) if self.send_now == Some(chat::SendNow::Declined) => !self
                .queued
                .iter()
                .map(|queued| &queued.id)
                .eq(request.messages.iter()),
            Some(request) => !self
                .queued
                .iter()
                .any(|queued| request.messages.contains(&queued.id)),
            None => self.queued.is_empty(),
        };
        if done {
            self.send_now_request = None;
            self.set_send_now(None, step);
            return;
        }
        self.release_send_now(step);
    }
    /// Settles a turn that made way once nothing it made way for is left to
    /// start: its messages were taken back or dropped first.
    pub(super) fn finish_hand_over(&mut self, step: &mut Step) {
        let Some(key) = self.hand_over.take() else {
            return;
        };
        let outcome = crate::notifications::Kind::Succeeded;
        let execution = self.execution.take();
        if let Some(run) = execution {
            RunActivity::Settled.publish(run, &mut step.events);
        }
        TurnBoundary::Finished {
            key: Some(key),
            outcome,
        }
        .publish(&mut step.events);
        if let Some(run) = execution {
            RunActivity::Finished { outcome }.publish(run, &mut step.events);
        }
        // A courier message held meanwhile starts the next turn instead.
        self.awaiting_courier = self.courier_held();
        let busy = !self.pending.is_empty() || self.awaiting_courier;
        self.status(
            busy,
            if !self.pending.is_empty() {
                "Claude turn ended; decisions remain"
            } else if busy {
                "Claude is starting a message from another session"
            } else {
                "Claude turn complete"
            },
            step,
        );
    }
    pub(super) fn finish_rejected_prompt(
        &mut self,
        id: &str,
        state: &str,
        frame: &Value,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;

        let outcome = if state == "cancelled" {
            Kind::Cancelled
        } else {
            Kind::Failed
        };
        let reason = (outcome == Kind::Failed).then(|| {
            let error = &frame["error"];
            error
                .as_str()
                .or_else(|| error["message"].as_str())
                .filter(|message| !message.trim().is_empty())
                .map_or_else(
                    || format!("Claude {state} the message before it started"),
                    str::to_owned,
                )
        });
        self.finish_without_result(id, outcome, reason, format!("Claude command {state}"), step);
    }

    pub(super) fn finish_without_result(
        &mut self,
        id: &str,
        outcome: crate::notifications::Kind,
        reason: Option<String>,
        detail: String,
        step: &mut Step,
    ) {
        use crate::notifications::Kind;

        let run = self.execution.take();
        if let Some(run) = run {
            RunActivity::Scope.publish(run, &mut step.events);
            if !self.turn_start.is_confirmed() {
                step.execution_without_usage = Some(run);
            }
        }
        if let Some(message) = reason {
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
        }
        TurnBoundary::Settled.publish(&mut step.events);
        if let Some(run) = run
            && outcome != Kind::Interrupted
        {
            RunActivity::Settled.publish(run, &mut step.events);
        }
        publish_turn_outcome(Some(format!("claude:{id}")), outcome, run, step);
        self.clear_between_turn_interrupts();
        self.advance_attention_generation();
        self.activity.end_turn();
        self.turn_carriers = Default::default();
        self.activity.set_compacting(false);
        self.awaiting_courier = self.courier_held();
        self.status(
            !self.pending.is_empty() || self.awaiting_courier,
            detail,
            step,
        );
    }

    pub(super) fn can_recover_idle_prompt(&self) -> bool {
        self.turn_prompt.is_some()
            && self.pending.is_empty()
            && !self.awaiting_courier
            && !self.courier_held()
            && self.hand_over.is_none()
            && !self.activity.is_compacting()
    }

    pub(super) fn idle_result_deadline(&self) -> Option<Instant> {
        match self.idle_result {
            Some(IdleResult::WaitingForResult(deadline)) => Some(deadline),
            Some(IdleResult::AwaitingStop) | None => None,
        }
    }

    pub(super) fn arm_idle_result_grace(&mut self) {
        if self.idle_result_deadline().is_none() {
            self.idle_result = Some(IdleResult::WaitingForResult(
                Instant::now() + IDLE_RESULT_GRACE,
            ));
        }
    }

    pub(super) fn retire_turn_submission(&mut self, step: &mut Step) {
        let Some(id) = self.turn_prompt.as_deref() else {
            return;
        };
        self.submissions.remove(id);
        let previous_len = self.queued.len();
        self.queued.retain(|queued| queued.id != id);
        if self.queued.len() != previous_len {
            step.events.push(Event::QueueChanged(self.queued.clone()));
        }
    }

    pub(super) fn expire_idle_prompt(&mut self) -> Option<Step> {
        if !self.can_recover_idle_prompt() {
            return None;
        }
        let id = self.turn_prompt.clone()?;
        let mut step = Step::default();
        self.retire_turn_submission(&mut step);
        self.send_now_request = None;
        self.set_send_now(None, &mut step);
        if self
            .tracked_compaction
            .as_ref()
            .is_some_and(|compact| compact.prompt == id)
        {
            self.tracked_compaction = None;
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude went idle without confirming compaction".into(),
            ));
        }
        self.end_stream("", &mut step);
        if self.interruption == Some(StopProgress::Accepted { reader: true }) {
            step.events.push(Event::ReaderStopAccepted);
        }
        self.finish_without_result(
            &id,
            crate::notifications::Kind::Interrupted,
            Some("Claude went idle without reporting how the message ended.".into()),
            "Claude is idle".into(),
            &mut step,
        );
        Some(step)
    }

    /// Whether a main-turn result is how the turn made way for the person's
    /// Send now rather than an ending of its own: Claude Code stopped it, or
    /// cut it short to start the messages as a new turn. A Stop the person
    /// pressed meanwhile makes it their stop, and a failure with its own
    /// account of itself is still that failure.
    pub(super) fn result_made_way(&self, frame: &Value) -> bool {
        self.send_now_request.is_some()
            && self.send_now.is_some_and(chat::SendNow::in_flight)
            && self.interruption.is_none()
            && cut_short(frame)
    }
    /// Settles a courier steer Claude Code dropped, which goes back to the
    /// courier to deliver after the turn. Only one a reset cleared after
    /// Claude Code held it may still run, so it stays delivered. One the
    /// courier was answered for at a Stop is not answered again.
    pub(super) fn drop_courier_steer(
        &mut self,
        admitted: bool,
        released: bool,
        state: &str,
        step: &mut Step,
    ) {
        use crate::chat::runtime::Rejection;
        self.settle_awaiting_courier(step);
        if released {
            // Claude Code 2.1.325 says what it drops before its answer to a
            // Stop, so this is a later version's: the message stays
            // delivered, at most once.
            tracing::warn!(
                state,
                "Claude Code dropped a courier message it had let go of at a Stop"
            );
            return;
        }
        let reset = admitted && state == "cleared";
        if !reset && self.turn_start.is_confirmed() {
            // Steering the same turn again would only be dropped again, taken
            // in or not.
            self.courier_refused_turn = Some(self.attention_generation);
        }
        self.courier_steer = Some(Err(if reset {
            Rejection::Unacknowledged(
                "Claude Code reset the conversation holding the message".into(),
            )
        } else {
            Rejection::Refused(format!("Claude Code {state} the message"))
        }));
    }
    /// Whether Claude Code holds a message the courier steered in, which
    /// starts the next turn if the one it was meant for has ended.
    pub(super) fn courier_held(&self) -> bool {
        self.submissions
            .values()
            .any(|submission| submission.courier && !submission.released)
    }
    /// Frees a conversation whose ended turn waited only on courier
    /// messages, once none is left. A turn Claude Code started since frees
    /// it with its own result.
    pub(super) fn settle_awaiting_courier(&mut self, step: &mut Step) {
        if !self.awaiting_courier || self.courier_held() {
            return;
        }
        self.awaiting_courier = false;
        if self.pending.is_empty() && !self.turn_start.is_started() {
            let detail = if self.ended_interrupted {
                chat::TURN_INTERRUPTED
            } else {
                "Claude turn complete"
            };
            self.status(false, detail, step);
        }
    }
    /// The admitted peer whose Stop answer can place it before the marker
    /// Claude Code is recording now.
    pub(super) fn peer_awaiting_stop_answer(&self) -> Option<&str> {
        self.stop_requests.iter().find_map(|stop| {
            if stop.generation != self.attention_generation
                || !self.controls.contains_key(&stop.request_id)
            {
                return None;
            }
            let id = stop.held_message.as_deref()?;
            self.submissions
                .get(id)
                .filter(|submission| submission.admitted && !submission.released)
                .map(|_| id)
        })
    }
    /// Shows a held stop's marker without waiting longer for the answer, as
    /// the turn goes idle or the wait runs out. It stays held, so a message
    /// the answer says the stopped turn took in still goes ahead of it.
    pub(super) fn show_held_stop_notice(&mut self, step: &mut Step) {
        if let Some(held) = &mut self.held_stop_notice
            && !held.shown
        {
            held.shown = true;
            step.events.push(Event::Item(held.marker.clone()));
        }
    }
    /// Settles a held stop's marker once there is nothing more to wait for:
    /// it follows what the stopped turn took in, `moved` saying whether this
    /// step showed some.
    pub(super) fn publish_held_stop_notice(&mut self, step: &mut Step, moved: bool) {
        let Some(held) = self.held_stop_notice.take() else {
            return;
        };
        if held.shown {
            if !moved {
                return;
            }
            step.events.push(Event::ItemsRemoved {
                ids: vec![held.marker.id.clone()],
            });
        }
        step.events.push(Event::Item(held.marker));
    }
    /// Claude Code answers a Stop with the commands it still holds. A courier
    /// message it took but no longer lists left its queue for the turn being
    /// stopped (Claude Code 2.1.325 lists every one still queued, held for
    /// the turn or being folded into it), so it is not coming later: the
    /// courier counts it delivered rather than wait on a start that may not
    /// be reported, and never gives it again.
    pub(super) fn release_courier_steer(
        &mut self,
        id: &str,
        still_queued: &Value,
        step: &mut Step,
    ) {
        if let Some(submission) = self.submissions.get_mut(id)
            && submission.courier
            && submission.admitted
            && !submission.released
            && let Some(held) = still_queued.as_array()
            && !held.iter().any(|uuid| uuid.as_str() == Some(id))
        {
            submission.released = true;
            // The turn took it in, so the conversation shows it, and it
            // no longer counts toward what Claude Code holds.
            if let Some(items) = submission.deferred.take() {
                step.events.extend(items.into_iter().map(Event::Item));
            }
            submission.deferred_bytes = 0;
            self.courier_steer = Some(Err(crate::chat::runtime::Rejection::Unacknowledged(
                "Claude Code took the message into the turn that was stopped".into(),
            )));
        }
    }
    pub(super) fn accept_user_prompt(&mut self, id: &str, step: &mut Step) {
        if self.accepted_user_prompts.iter().any(|known| known == id) {
            return;
        }
        self.accepted_user_prompts.push_back(id.into());
        if self.accepted_user_prompts.len() > 2048 {
            self.accepted_user_prompts.pop_front();
        }
        for id in self.recent_failed_agents.drain(..) {
            self.unconfirmed_agents.insert(id.clone());
            step.events.push(subagent_status(
                id,
                ToolStatus::Ended,
                Some("Failed before the current prompt; see its transcript"),
                false,
            ));
        }
    }

    pub(super) fn start_turn(&mut self, step: &mut Step) {
        self.idle_result = None;
        self.ended_interrupted = false;
        if self.turn_start.begin() {
            if self.between_turn_stop_generation.take() == Some(self.attention_generation) {
                // A between-turn Stop may still answer for a courier
                // message, but it cannot settle this turn.
                self.clear_between_turn_interrupts();
            }
            // A stop's marker still held for an answer that never came
            // belongs to the turn before.
            self.publish_held_stop_notice(step, false);
            self.suggestion_turn = None;
            step.events.push(Event::PromptSuggestionCleared);
            self.stop_marked = false;
            TurnBoundary::Started.publish(&mut step.events);
        }
    }
    pub(super) fn confirm_turn_start(&mut self, step: &mut Step) {
        self.start_turn(step);
        if self.turn_start.confirm() {
            self.activity.start_turn();
            TurnBoundary::StartConfirmed.publish(&mut step.events);
        }
    }

    pub(super) fn advance_attention_generation(&mut self) {
        self.attention_generation = self.attention_generation.wrapping_add(1);
        self.turn_start.reset();
        self.turn_prompt_received = false;
        self.idle_result = None;
        if let Some(prompt) = self.turn_prompt.take() {
            self.retired_prompts.push_back(prompt);
            if self.retired_prompts.len() > chat::QueuedMessage::LIMIT {
                self.retired_prompts.pop_front();
            }
        }
    }

    pub(super) fn is_turn_prompt(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.turn_prompt.as_deref() == Some(id))
    }

    pub(super) fn matches_turn_command(&self, frame: &Value) -> bool {
        frame["command_uuid"]
            .as_str()
            .filter(|id| !id.is_empty())
            .is_none_or(|id| {
                self.turn_prompt
                    .as_deref()
                    .map_or(self.hand_over.is_none(), |prompt| prompt == id)
            })
    }

    /// Recognize a repeated terminal carrier before it can settle a newer turn.
    pub(super) fn new_root_result(&mut self, uuid: Option<&str>) -> bool {
        use sha2::{Digest, Sha256};

        let Some(uuid) = uuid.filter(|id| !id.is_empty()) else {
            return true;
        };
        let id: [u8; 32] = Sha256::digest(uuid.as_bytes()).into();
        if self.root_results.contains(&id) {
            return false;
        }
        self.root_results.push_back(id);
        if self.root_results.len() > 2048 {
            self.root_results.pop_front();
        }
        true
    }

    pub(super) fn confirm_root_message(&mut self, frame: &Value, id: &str, step: &mut Step) {
        use sha2::{Digest, Sha256};

        if frame["isReplay"] == true || !self.matches_turn_command(frame) {
            return;
        }
        let id: [u8; 32] = Sha256::digest(id.as_bytes()).into();
        if self.root_message_starts.contains(&id) {
            return;
        }
        self.root_message_starts.push_back(id);
        if self.root_message_starts.len() > 2048 {
            self.root_message_starts.pop_front();
        }
        self.confirm_turn_start(step);
    }
    pub(super) fn status(&mut self, busy: bool, detail: impl Into<String>, step: &mut Step) {
        self.activity.set_reserved(busy);
        if !busy {
            // Claude Code compacts only within a turn, so one that has
            // ended has stopped compacting, whatever it last said.
            self.activity.set_compacting(false);
            step.events.push(Event::Waiting(false));
            // A Stop pressed while no turn ran stops nothing that is left,
            // and must not stop the next turn.
            self.clear_stop();
        }
        let event = self.progress(detail);
        step.events.push(event);
    }
    /// Whether the turn is being stopped: Claude Code accepted a Stop, or
    /// the person pressed one while the turn ran, and the turn has not ended.
    pub(super) fn stopping(&self) -> bool {
        self.activity.is_busy()
            && match self.interruption {
                Some(StopProgress::Accepted { .. }) => true,
                Some(StopProgress::Pending) => self.turn_start.is_started(),
                None => false,
            }
    }
    /// Claude Code reported what the turn is doing: the status says so
    /// unless the turn is being stopped or compacting the conversation.
    pub(super) fn progress(&mut self, detail: impl Into<String>) -> Event {
        self.reported = detail.into();
        self.compaction_failed = false;
        self.turn_status()
    }
    /// The status of the turn. A Stop decides the turn, and a compaction
    /// holds it until it ends: what else the turn reports meanwhile, such as
    /// a queued message's progress, waits beneath them.
    pub(super) fn turn_status(&self) -> Event {
        let detail = if self.stopping() {
            chat::TURN_STOPPING
        } else if self.activity.is_compacting() {
            COMPACTING
        } else if self.compaction_failed {
            COMPACTION_FAILED
        } else if self.reported.is_empty() {
            // Nothing was reported yet: the turn is at work.
            WORKING
        } else {
            &self.reported
        };
        self.activity.status(detail)
    }
    /// Claude Code's `system/status`: what the running turn is doing, or,
    /// as `null`, that what it last named is over. A frame that only
    /// reports a permission mode carries `null` too, and changes nothing.
    pub(super) fn provider_status(&mut self, frame: &Value, step: &mut Step) {
        // A subagent's compaction is its own, as its boundary is.
        if frame["parent_tool_use_id"]
            .as_str()
            .is_some_and(|parent| !parent.is_empty())
        {
            return;
        }
        if frame["status"].is_string() && self.matches_turn_command(frame) {
            self.turn_prompt_received |= self.is_turn_prompt(frame["command_uuid"].as_str());
            self.idle_result = None;
        }
        match frame["status"].as_str() {
            Some("compacting") => {
                if self.activity.is_compacting() {
                    // Claude Code repeats it while the compaction runs.
                    return;
                }
                // Claude Code compacts only within a turn. One that it
                // started by itself, such as for a background task's notice,
                // or the one that takes the messages a Send now made way for,
                // says nothing else of starting until its first model
                // request, which waits for the compaction: until then the
                // conversation would read as idle or as the turn before it,
                // and a Stop as stopping nothing.
                let was_busy = self.activity.is_busy();
                if !self.turn_start.is_started() || !was_busy {
                    self.confirm_turn_start(step);
                }
                if !was_busy {
                    self.status(true, WORKING, step);
                }
                self.activity.set_compacting(true);
                step.events.push(self.turn_status());
            }
            // Claude Code 2.1.325 names `requesting` too, which starts each
            // model request. A value a later version adds is an identifier,
            // not words, so the turn reads as at work, which any such status
            // is. Between turns there is nothing to report: the turn's own
            // start says it is at work.
            Some(_) if self.activity.is_busy() => {
                let event = self.progress(WORKING);
                step.events.push(event);
            }
            Some(_) => {}
            // Claude Code reports a change of permission mode, which `system`
            // has applied, with a `null` status of its own: that names no
            // compaction, and Claude Code may still be compacting.
            None if frame.get("permissionMode").is_some()
                && frame.get("compact_result").is_none() => {}
            None => {
                let failed = frame["compact_result"] == "failed";
                if failed {
                    tracing::warn!(
                        error = %super::super::diagnostic_preview(string(frame, "compact_error").as_bytes(), 256),
                        "Claude could not compact the conversation"
                    );
                }
                self.end_compaction(failed, step);
            }
        }
    }
    /// The compaction Claude Code reported is over: the status goes back to
    /// what the turn was doing, or says that it failed until the turn goes
    /// on to something else.
    pub(super) fn end_compaction(&mut self, failed: bool, step: &mut Step) {
        if !self.activity.is_compacting() {
            return;
        }
        self.activity.set_compacting(false);
        self.compaction_failed = failed;
        step.events.push(self.turn_status());
    }
    pub(super) fn retire(&mut self, id: String, step: &mut Step) {
        self.pending.remove(&id);
        step.events.push(Event::RequestResolved { id: id.clone() });
        // A background decision can arrive before or after the main result,
        // so the adapter may already be idle when it is answered. Once no
        // request or active turn remains, forget between-turn interruption:
        // this idle generation also identifies the next prompt.
        if self.pending.is_empty() && !self.turn_start.is_started() {
            self.clear_between_turn_interrupts();
            // A courier message Claude Code holds for its next turn still
            // keeps the conversation at work.
            let detail = if self.awaiting_courier {
                "Claude is starting a message from another session"
            } else if self.ended_interrupted {
                chat::TURN_INTERRUPTED
            } else {
                "Claude turn complete"
            };
            self.status(self.awaiting_courier, detail, step);
        }
        self.retired.push_back(id);
        if self.retired.len() > 512 {
            self.retired.pop_front();
        }
    }
    pub(super) fn interrupt(&mut self, reader: bool) -> Result<Step, String> {
        let generation = self.attention_generation;
        // Either of two attempts can confirm Stop. Further presses
        // leave room for other controls if Claude never answers.
        if matches!(self.interruption, Some(StopProgress::Accepted { .. }))
            || self
                .controls
                .values()
                .filter(|request| interrupt_generation(request) == Some(generation))
                .nth(1)
                .is_some()
        {
            return Ok(Step::default());
        }
        let mut step = self.control(json!({"subtype":"interrupt", "_cagents_turn": generation}))?;
        let in_courier_gap = self.awaiting_courier && !self.turn_start.is_started();
        if in_courier_gap || !self.activity.is_busy() {
            self.between_turn_stop_generation = Some(generation);
        }
        let held_message = self
            .submissions
            .iter()
            .find(|(_, submission)| submission.courier && !submission.released)
            .map(|(id, _)| id.clone());
        self.stop_requests.push_back(StopRequest {
            request_id: string(&step.writes[0], "request_id").to_owned(),
            generation,
            reader,
            in_courier_gap,
            held_message,
        });
        // Make room for MAX_PENDING recent retired Stops even when
        // every control slot is occupied. Pending Stops keep their scope.
        if self.stop_requests.len() > 2 * MAX_PENDING
            && let Some(oldest_retired) = self
                .stop_requests
                .iter()
                .position(|stop| !self.controls.contains_key(&stop.request_id))
        {
            self.stop_requests.remove(oldest_retired);
        }
        self.interruption = self.activity.is_busy().then_some(StopProgress::Pending);
        // Until the turn ends it takes nothing more: what is written
        // meanwhile waits rather than steer into a turn being stopped.
        // What the turn last reported is over: should Claude Code
        // refuse the Stop, the turn goes on at work.
        if self.stopping() {
            self.status(true, WORKING, &mut step);
        }
        Ok(step)
    }

    pub(super) fn clear_stop(&mut self) {
        self.interruption = None;
        if matches!(self.idle_result, Some(IdleResult::AwaitingStop)) {
            self.idle_result = None;
        }
    }

    pub(super) fn clear_between_turn_interrupts(&mut self) {
        self.between_turn_stop_generation = None;
        self.clear_stop();
        // The same generation identifies the next turn and its own controls.
        self.controls
            .retain(|_, request| interrupt_generation(request) != Some(self.attention_generation));
    }
    pub(super) fn save_stop(&self, session: Option<&str>, stop: &StopReceipt) {
        if let (Some(root), Some(session)) = (&self.saved_root, session)
            && let Err(error) = stop_markers::save(root, session, stop, self.saved_source.as_ref())
        {
            tracing::warn!(%error, "Cannot save Claude stop marker");
        }
    }

    pub(super) fn interrupt_accepted(&mut self, generation: u64, reader: bool, step: &mut Step) {
        if let Some(ended) = self.deferred_attention.remove(&generation) {
            self.finish_deferred(generation, ended, true, step);
        } else if generation == self.attention_generation && self.interruption.is_some() {
            self.interruption = Some(StopProgress::Accepted { reader });
            if matches!(self.idle_result, Some(IdleResult::AwaitingStop)) {
                self.idle_result = None;
                if self.can_recover_idle_prompt() {
                    self.arm_idle_result_grace();
                }
            }
            // Claude Code has stopped the turn, which still has to end.
            step.events.push(self.turn_status());
        }
    }

    pub(super) fn finish_deferred(
        &mut self,
        generation: u64,
        ended: DeferredAttention,
        accepted: bool,
        step: &mut Step,
    ) {
        let latest = generation.wrapping_add(1) == self.attention_generation
            && !self.turn_start.is_started()
            && self.session_id == ended.session;
        // Run outcomes retain their own identity even after a newer turn
        // owns the conversation and its notification preview.
        step.suppress_current_notification = !latest;
        let outcome = if accepted {
            self.save_stop(ended.session.as_deref(), &ended.stop);
            if latest {
                self.settle_stopped_calls(None, step);
                step.events
                    .push(Event::Item(chat::stopped_notice(ended.stop.id)));
                self.ended_interrupted = true;
                // A courier message the stopped turn took in no longer holds
                // the conversation.
                self.awaiting_courier &= self.courier_held();
                let busy = !self.pending.is_empty() || self.awaiting_courier;
                self.status(
                    busy,
                    if !self.pending.is_empty() {
                        "Claude turn ended; decisions remain"
                    } else if busy {
                        "Claude is starting a message from another session"
                    } else {
                        chat::TURN_INTERRUPTED
                    },
                    step,
                );
            }
            crate::notifications::Kind::Cancelled
        } else {
            if let Some(message) = ended.abort_diagnostic
                && (latest || ended.execution.is_some())
            {
                if let Some(run) = ended.execution {
                    RunActivity::Scope.publish(run, &mut step.events);
                }
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
            ended.outcome
        };
        publish_turn_outcome(ended.key, outcome, ended.execution, step);
    }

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
    /// Bytes of queued messages Claude Code has yet to take.
    pub(super) fn retained_bytes(&self) -> usize {
        self.submissions
            .values()
            .map(|submission| submission.deferred_bytes)
            .sum()
    }

    /// Writes a prompt; `courier` marks one the courier steered in, and `id`
    /// is the ID to give it in place of a new random one.
    pub(super) fn submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        courier: bool,
        id: Option<uuid::Uuid>,
    ) -> Result<Step, String> {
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
        if self.submissions.len() >= chat::QueuedMessage::LIMIT {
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
        step.events.push(Event::PromptSuggestionCleared);
        self.message(&frame, &mut step)?;
        if self.async_input {
            let delivery = if mode == PromptMode::Steer {
                chat::QueueDelivery::NextStep
            } else {
                chat::QueueDelivery::NextTurn
            };
            let input = QueuedInput::new(id.clone(), text, attachments, delivery);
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
                    step.events.push(Event::QueueChanged(self.queued.clone()));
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
                    courier,
                    released: false,
                },
            );
        }
        step.writes.push(frame);
        if mode == PromptMode::Steer && self.tracked_compaction.take().is_some() {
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
            self.turn_start.submit(id);
            self.status(true, WORKING, &mut step);
        }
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
        let description = if question {
            crate::chat::CLAUDE_QUESTION_WAITING.to_owned()
        } else {
            permission_description(
                name,
                &request["input"],
                &[
                    string(request, "description"),
                    &clean_permission_text(string(request, "decision_reason")),
                ],
            )
        };
        // Claude answers questions through can_use_tool too, but the reader
        // is submitting answers, not granting permission to run a tool.
        let mut actions = vec![choice(
            "allow",
            if question {
                "Submit answers"
            } else {
                "Allow once"
            },
        )];
        if !question && let Some(suggestions) = session_permission_suggestions(request) {
            let mut session = choice("allow_session", "Allow for session");
            // The rules the choice would add, as Claude Code writes one in
            // settings: `Bash(git push:*)`.
            let rules: Vec<String> = suggestions
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|suggestion| suggestion["rules"].as_array().into_iter().flatten())
                .map(|rule| {
                    format!(
                        "{}({})",
                        string(rule, "toolName"),
                        string(rule, "ruleContent")
                    )
                })
                .collect();
            session.description = format!("Allows {} until this session ends.", rules.join(", "));
            actions.push(session);
        }
        actions.push(choice(
            "deny",
            match fields.len() {
                _ if !question => "Deny",
                1 => "Skip question",
                _ => "Skip questions",
            },
        ));
        let event = Request {
            kind: if question {
                chat::RequestKind::Question
            } else {
                chat::RequestKind::Approval
            },
            id: id.clone(),
            title: if question {
                "Claude questions".to_owned()
            } else {
                format!("Claude: {name}")
            },
            description,
            fields,
            actions,
        };
        self.pending.insert(id, raw);
        Ok(Step {
            events: vec![Event::Request(event)],
            ..Step::default()
        })
    }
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
        let mut step = Step::default();
        for (record, message) in records.iter().zip(messages) {
            if let Some(gap) = record.gap {
                step.events.push(Event::Item(gap_item(gap)));
                continue;
            }
            if let Some(message) = message {
                self.apply_message(message, &mut step, true, false);
            }
            step.events.extend(
                record
                    .stop_markers
                    .iter()
                    .map(|id| Event::Item(chat::stopped_notice(id.clone()))),
            );
        }
        Ok(step)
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
        self.apply_message(message, step, history, fresh_live_carrier);
        Ok(())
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
        let event_start = step.events.len();
        let mut global_task_removals = Vec::new();
        let mut retired_agents = Vec::new();
        if matches!(content, MessageContent::Stop) {
            let id = frame["message"]["id"].as_str().unwrap_or(carrier);
            let marker = chat::stopped_notice(format!("{id}:0"));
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
            step.events.push(Event::Subagent {
                id: parent.into(),
                kind: String::new(),
                description: String::new(),
                status: self
                    .unconfirmed_agents
                    .remove(parent)
                    .then_some(ToolStatus::Running),
                background: None,
                model: None,
                waiting: Some(false),
                detail: Some(String::new()),
            });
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
                || (!history && child.is_none() && self.compaction_summary_due));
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
                                let background = child.is_none().then(|| {
                                    block["input"]["run_in_background"].as_bool() == Some(true)
                                });
                                if background == Some(true) {
                                    self.background_agents.insert(tool_id.clone());
                                }
                                let input = &block["input"];
                                let kind = agent_label(
                                    string(input, "name"),
                                    string(input, "description"),
                                    string(input, "subagent_type"),
                                );
                                if !kind.is_empty() {
                                    self.labelled_agents.insert(tool_id.clone());
                                }
                                step.events.push(Event::Subagent {
                                    model: block["input"]["model"].as_str().map(str::to_owned),
                                    waiting: None,
                                    detail: None,
                                    id: tool_id.clone(),
                                    kind: kind.into(),
                                    description: string(&block["input"], "description").into(),
                                    status: item.content.status(),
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
                                    command_content(String::new(), command, String::new(), action)
                                }
                                Some(ToolKind::Changes) => ItemContent::Changes {
                                    changes: Vec::new(),
                                    status: ToolStatus::Running,
                                },
                                kind => ItemContent::Tool {
                                    name: match kind {
                                        Some(ToolKind::Agent) => "Agent",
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
                        let text = content_text(&block["content"]);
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
                                self.foreground_tasks.retain(|known| known != task);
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
                            if launched && ended.is_none() {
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
                            step.events.push(Event::Subagent {
                                model: None,
                                waiting: None,
                                detail: (status == ToolStatus::Failed).then(|| {
                                    if let ItemContent::Tool { output, .. } = &item.content {
                                        bounded_failure_detail([output.as_str()])
                                    } else {
                                        "The agent failed without reporting a reason".into()
                                    }
                                }),
                                id: tool_id.clone(),
                                kind: String::new(),
                                description: String::new(),
                                status: Some(status),
                                // Claude Code may move an agent it started in
                                // the foreground there unasked.
                                background: background.then_some(true),
                            });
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
                        } else {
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
                    if let Event::Item(item) = event {
                        chat::failure::mark_provider_error(Provider::Claude, item);
                    }
                }
            }
            if child.is_none() && frame["context_usage"].is_object() {
                self.context_report(&frame["context_usage"]);
                step.events.push(Event::Usage(self.usage.clone()));
            }
            if let Some(error) = frame["error"].as_str() {
                step.events.push(Event::Error {
                    message: chat::failure::claude_error_report(
                        error,
                        &content_text(&message["content"]),
                    ),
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
            step.events.push(Event::Subagent {
                model: None,
                waiting: None,
                detail: None,
                id: parent.into(),
                // The Agent call's label, once published, outranks what a
                // child's frame may carry; an empty kind leaves it in place.
                kind: if self.labelled_agents.contains(parent) {
                    String::new()
                } else {
                    agent_label(
                        "",
                        string(frame, "task_description"),
                        string(frame, "subagent_type"),
                    )
                    .into()
                },
                description: string(frame, "task_description").into(),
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

    /// The one call, in any transcript, a task's `tool_use_id` names, unless
    /// that call starts or resumes a subagent. An Agent's task is its
    /// subagent, and a resumed agent's task names the `SendMessage` that
    /// resumed it: both report on the agent, not on work the call started.
    ///
    /// A background command the tool cache let go of while it ran is still
    /// its call.
    pub(super) fn task_call(&self, tool: &str) -> Option<ScopedId> {
        let mut calls = self
            .tools
            .iter()
            .chain(&self.evicted_launches)
            .filter(|(key, _)| key.id == tool);
        let (call, tool) = calls.next()?;
        (calls.next().is_none() && !matches!(tool.kind, ToolKind::Agent | ToolKind::SendMessage))
            .then(|| call.clone())
    }

    /// A shell command Claude Code moved to the background is acknowledged
    /// at once, with the task's ID and the file its output goes to, which are
    /// the model's to use. The command has not finished: it runs until its
    /// task's notification settles it, which a replayed history may already
    /// hold.
    ///
    /// Returns whether a prior completion already settled the command.
    pub(super) fn background_launch(
        &self,
        tool: &str,
        history: bool,
        content: &mut ItemContent,
    ) -> bool {
        let ItemContent::Command {
            output,
            status: status @ ToolStatus::Succeeded,
            action: CommandAction::Run,
            ..
        } = content
        else {
            return false;
        };
        output.clear();
        *status = ToolStatus::Running;
        let outcome = self
            .task_outcomes
            .iter()
            .find(|(call, _)| call == tool)
            .map(|(_, outcome)| TaskOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary: self.tool_bodies.load(&outcome.summary).unwrap_or_default(),
            });
        match outcome.as_ref().or_else(|| self.history_outcomes.get(tool)) {
            Some(outcome) => {
                outcome.settle(content);
                true
            }
            // A history that never recorded the outcome cannot be waited on:
            // the Claude Code process that ran the command ended, and its
            // background commands with it. How the command went is unknown,
            // so it is not shown as having succeeded.
            None if history => {
                *status = ToolStatus::Stopped;
                output.push_str(UNRECORDED_BACKGROUND_RESULT);
                false
            }
            None => false,
        }
    }

    /// Settle the call a background task's notification names, wherever it
    /// is shown, and keep the outcome for a launch acknowledgement still to
    /// come.
    pub(super) fn settle_task_call(&mut self, tool: &str, outcome: TaskOutcome, step: &mut Step) {
        self.remember_outcome(tool, &outcome);
        let Some(key) = self.task_call(tool) else {
            return;
        };
        let item = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key))
            .and_then(|tool| tool.load(&self.tool_bodies));
        self.launches.retain(|known| known != &key);
        self.forget_evicted_launch(&key);
        let Some(mut item) = item else {
            if let Some(tool) = self.tools.get_mut(&key) {
                tool.status = Some(outcome.status);
            }
            step.events.push(key.settlement_with(
                outcome.status,
                outcome.exit_code,
                Some(chat::ToolSettlementDetail::CommandSummary(outcome.summary)),
            ));
            return;
        };
        let before = item.content.clone();
        outcome.settle(&mut item.content);
        if item.content == before {
            return;
        }
        self.tool(key.parent.as_deref(), &item);
        step.events.push(match key.parent {
            Some(parent) => Event::SubagentItem { id: parent, item },
            None => Event::Item(item),
        });
    }

    /// Remember which call a background shell task belongs to.
    pub(super) fn command_task_call(&mut self, task: &str, tool: &str) {
        self.command_task_calls.retain(|(known, _)| known != task);
        self.command_task_calls
            .push_back((task.to_owned(), tool.to_owned()));
        if self.command_task_calls.len() > MAX_TOOLS {
            self.command_task_calls.pop_front();
        }
    }

    /// Claude Code's level signal: every live background task, replacing the
    /// last set. The edge frames that start and end a task can go missing,
    /// so a task leaving the level is what says it stopped running.
    ///
    /// An agent that leaves it while background work it started is still in
    /// it has paused on that work, even when its notification only said it
    /// completed. One that leaves with none, still shown as running, ended
    /// without a notice reaching this conversation; how it went is unknown.
    /// So is how a command went that leaves it before its notice arrives.
    /// A notice that arrives later still says.
    pub(super) fn background_level(&mut self, frame: &Value, step: &mut Step) {
        let Some(tasks) = frame["tasks"].as_array() else {
            return;
        };
        let live = tasks
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        for task in tasks {
            if let (Some(id), Some(parent)) =
                (task["task_id"].as_str(), task["parent_task_id"].as_str())
            {
                self.task_parent(id, parent);
            }
        }
        // A task that is not activity, such as a watcher, keeps nothing waiting.
        let activity = tasks
            .iter()
            .filter(|task| task["ambient"].as_bool() != Some(true));
        let launchers = activity
            .clone()
            .filter_map(|task| task["parent_task_id"].as_str())
            .collect::<HashSet<_>>();
        self.level_activity = activity
            .filter_map(|task| task["task_id"].as_str())
            .map(str::to_owned)
            .collect();
        let Some(previous) = self.background_level.replace(live.clone()) else {
            return;
        };
        let mut left = previous.difference(&live).cloned().collect::<Vec<_>>();
        left.sort();
        for task in left {
            match self.task_agent(&task, None, false) {
                Ok(Some(owner)) => {
                    let ended = self.ended_agent(&owner);
                    let waiting = self.waiting_agents.contains(&owner);
                    if launchers.contains(task.as_str()) {
                        if !waiting
                            && !matches!(ended, Some(ToolStatus::Stopped | ToolStatus::Failed))
                        {
                            self.update_task_agent(
                                &task,
                                Some(&owner),
                                false,
                                Some(ToolStatus::Waiting),
                                ToolStatus::Waiting,
                                Some(WAITING_ON_BACKGROUND),
                                step,
                            );
                        }
                    } else if ended.is_none() && !waiting && self.background_agents.contains(&owner)
                    {
                        self.unreported_agents.retain(|known| known != &owner);
                        self.unreported_agents.push_back(owner.clone());
                        if self.unreported_agents.len() > MAX_TOOLS {
                            self.unreported_agents.pop_front();
                        }
                        self.update_task_agent(
                            &task,
                            Some(&owner),
                            false,
                            Some(ToolStatus::Ended),
                            ToolStatus::Ended,
                            Some(ENDED_UNREPORTED),
                            step,
                        );
                    }
                }
                Ok(None) => {
                    let call = self
                        .command_task_calls
                        .iter()
                        .find(|(known, _)| known == &task)
                        .map(|(_, call)| call.clone());
                    if let Some(call) = call
                        && self.launches.iter().any(|launch| launch.id == call)
                    {
                        self.settle_task_call(&call, TaskOutcome::new(ToolStatus::Ended, ""), step);
                    }
                    self.tasks.retain(|running| running != &task);
                    self.task_ended(&task, ToolStatus::Ended);
                    self.foreground_tasks.retain(|known| known != &task);
                    let row = ScopedId::new(None, &format!("claude-task:{task}"));
                    if self.tools.get(&row).and_then(|item| item.status)
                        == Some(ToolStatus::Running)
                    {
                        self.settle_task_row(&task, ToolStatus::Ended, step);
                    }
                }
                Err(()) => {}
            }
        }
    }

    /// Remember that `parent` started `task`, as the newest link. Past the
    /// bound, the oldest link no live work leads through goes first: a helper
    /// paused on its work reports nothing, so its link to the agent it serves
    /// is refreshed by nothing either.
    pub(super) fn task_parent(&mut self, task: &str, parent: &str) {
        if task == parent {
            return;
        }
        self.task_parents.retain(|(known, _)| known != task);
        self.task_parents.push_back((task.into(), parent.into()));
        if self.task_parents.len() <= MAX_TOOLS {
            return;
        }
        let mut in_use = HashSet::new();
        for live in &self.level_activity {
            let mut at = live.as_str();
            while in_use.insert(at.to_owned()) {
                match self.task_parents.iter().find(|(known, _)| known == at) {
                    Some((_, parent)) => at = parent,
                    None => break,
                }
            }
        }
        let stale = self
            .task_parents
            .iter()
            .position(|(known, _)| !in_use.contains(known))
            .unwrap_or(0);
        self.task_parents.remove(stale);
    }

    /// The task an agent runs as: Claude Code names an agent's task by the
    /// agent ID it gave the agent.
    fn agent_task(&self, tool: &str) -> Option<&str> {
        self.agent_task_calls
            .iter()
            .rev()
            .find(|(known, _)| known == tool)
            .map(|(_, task)| task)
            .or_else(|| {
                self.agent_calls
                    .iter()
                    .rev()
                    .find(|(_, known)| known == tool)
                    .map(|(agent, _)| agent)
            })
            .map(String::as_str)
    }

    /// Whether `task`, or work it started at any depth, is activity in the
    /// last level.
    fn level_holds(&self, task: &str) -> bool {
        self.level_activity.iter().any(|live| {
            let mut at = live.as_str();
            // Each step goes one task further up; a cycle can't outlast them.
            for _ in 0..=self.task_parents.len() {
                if at == task {
                    return true;
                }
                match self.task_parents.iter().find(|(known, _)| known == at) {
                    Some((_, parent)) => at = parent,
                    None => return false,
                }
            }
            false
        })
    }

    /// Give each agent waiting on its own background work, none of which the
    /// level still holds, until [`STRANDED_AGENT_GRACE`] to be resumed.
    /// Claude Code resumes one when its work reports back, so between levels
    /// the agent can be briefly absent with nothing to wait on. One whose work
    /// was stopped, or that never resumes, would otherwise wait forever and
    /// keep its conversation at work.
    pub(super) fn review_stranded_agents(&mut self, now: Instant) {
        if self.background_level.is_none() {
            // Nothing says what is still running.
            self.stranded_agents.clear();
            return;
        }
        let waiting = self.waiting_agents.iter().cloned().collect::<Vec<_>>();
        self.stranded_agents
            .retain(|tool, _| waiting.contains(tool));
        for tool in waiting {
            // An agent whose task isn't known can't be followed in the level.
            let Some(task) = self.agent_task(&tool) else {
                self.stranded_agents.remove(&tool);
                continue;
            };
            if self.level_holds(task) {
                self.stranded_agents.remove(&tool);
            } else if !self.stranded_agents.contains_key(&tool)
                // Only work the level was seen to attribute to the agent says
                // it is gone: a version that names no task's parent says
                // nothing of whose work is left.
                && self.task_parents.iter().any(|(_, parent)| parent == task)
            {
                self.stranded_agents
                    .insert(tool, now + STRANDED_AGENT_GRACE);
            }
        }
    }

    pub(super) fn stranded_deadline(&self) -> Option<Instant> {
        self.stranded_agents.values().min().copied()
    }

    /// End the agent whose grace ran out first, if one has, as one that
    /// stopped without reporting: a notice that arrives later still says how
    /// it went, and a resumed run works again.
    pub(super) fn expire_stranded_agent(&mut self, now: Instant) -> Option<Step> {
        let tool = self
            .stranded_agents
            .iter()
            .filter(|(_, at)| **at <= now)
            .min_by_key(|(_, at)| **at)
            .map(|(tool, _)| tool.clone())?;
        self.stranded_agents.remove(&tool);
        let mut step = Step::default();
        let Some(task) = self
            .agent_task(&tool)
            .filter(|_| self.waiting_agents.contains(&tool))
            .map(str::to_owned)
        else {
            return Some(step);
        };
        self.unreported_agents.retain(|known| known != &tool);
        self.unreported_agents.push_back(tool.clone());
        if self.unreported_agents.len() > MAX_TOOLS {
            self.unreported_agents.pop_front();
        }
        self.update_task_agent(
            &task,
            Some(&tool),
            false,
            Some(ToolStatus::Ended),
            ToolStatus::Ended,
            Some(STRANDED),
            &mut step,
        );
        self.reconcile_waiting_agents(&mut step);
        // It has stopped waiting whether or not its row changed.
        self.waiting_agents.remove(&tool);
        Some(step)
    }

    /// Keep how a task ended for a launch acknowledgement still to come.
    pub(super) fn remember_outcome(&mut self, tool: &str, outcome: &TaskOutcome) {
        let previous = self.task_outcomes.iter().position(|(call, _)| call == tool);
        let summary = self.tool_bodies.save(
            &outcome.summary,
            outcome.summary.len(),
            previous.map(|index| &self.task_outcomes[index].1.summary),
        );
        let old = previous.and_then(|index| self.task_outcomes.remove(index));
        self.task_outcomes.push_back((
            tool.to_owned(),
            RememberedOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary,
            },
        ));
        if let Some((_, old)) = old.or_else(|| {
            (self.task_outcomes.len() > MAX_TOOLS)
                .then(|| self.task_outcomes.pop_front())
                .flatten()
        }) {
            self.tool_bodies.remove(old.summary);
        }
    }

    /// Remember what a frame from inside an agent, or a task's lifecycle,
    /// says runs nested, whatever depth that agent is at.
    pub(super) fn observe_nested(&mut self, frame: &Value) {
        for (name, call) in spawning_calls(frame) {
            if name == "SendMessage" {
                self.nested_messages.insert(call);
            } else {
                self.nested_calls.insert(call);
            }
        }
        // An agent's task says how deep it was spawned; the lead's own
        // agents are at depth one.
        if string(frame, "subtype") == "task_started"
            && frame["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
        {
            self.nested_calls.insert(string(frame, "tool_use_id"));
        }
        // A helper resumed by message forwards its conversation under the
        // call that first started it, which this conversation may never have
        // seen: the worker started it before Claude Code restarted, or long
        // enough ago that the call has left the tool cache. Each forwarded
        // frame names the helper's task, which its resumed run's task_started
        // has already shown to be nested.
        if let Some(call) = frame["parent_tool_use_id"]
            .as_str()
            .filter(|call| !call.is_empty())
            && frame["agent_id"]
                .as_str()
                .is_some_and(|task| self.nested_tasks.contains(task))
        {
            self.nested_calls.insert(call);
        }
    }

    /// Whether a call started a conversation inside one of this
    /// conversation's agents, rather than one of its own.
    pub(super) fn nested_call(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && (self.nested_calls.contains(tool) || self.nested_agent_tool(tool))
    }

    pub(super) fn nested_agent_tool(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && self.tools.iter().any(|(key, item)| {
                key.id == tool && key.parent.is_some() && item.kind == ToolKind::Agent
            })
    }

    pub(super) fn agent_tool(&self, tool: &str) -> bool {
        self.tools.contains_key(&ScopedId::new(None, tool))
            && self.unique_tool_kind(tool, ToolKind::Agent)
    }

    pub(super) fn unique_tool_kind(&self, tool: &str, expected: ToolKind) -> bool {
        let mut candidates = self.tools.iter().filter(|(key, _)| key.id == tool);
        candidates
            .next()
            .is_some_and(|(_, item)| item.kind == expected)
            && candidates.next().is_none()
    }

    /// Notifications have no transcript scope. Resolve only one existing Agent,
    /// and never let a contradictory tool hint retarget a known task owner.
    pub(super) fn task_agent(
        &self,
        task: &str,
        reported: Option<&str>,
        started: bool,
    ) -> Result<Option<String>, ()> {
        if reported.is_some_and(|tool| {
            self.nested_call(tool) && self.tools.keys().filter(|key| key.id == tool).count() <= 1
        }) {
            // An unscoped lifecycle notice for a helper of a worker cannot
            // promote that helper into a direct child of the lead. The helper
            // may have left the tool cache; a raw ID that more than one
            // transcript uses is ambiguous and resolves below.
            return Err(());
        }
        let launched = self
            .agent_calls
            .iter()
            .find(|(agent, _)| agent == task)
            .map(|(_, tool)| tool.as_str());
        let bindings = || {
            self.agent_task_calls
                .iter()
                .filter(|(_, known)| known == task)
        };
        let owner = launched
            .or_else(|| {
                bindings()
                    .find(|(tool, _)| self.agent_tool(tool))
                    .map(|(tool, _)| tool.as_str())
            })
            .or_else(|| bindings().next().map(|(tool, _)| tool.as_str()));
        if let Some(owner) = owner {
            if (self.tools.keys().any(|key| key.id == owner) && !self.agent_tool(owner))
                || bindings().any(|(tool, _)| {
                    tool != owner
                        && (self.agent_tool(tool)
                            || (launched.is_none() && !self.agent_tool(owner)))
                })
            {
                return Err(());
            }
            // SendMessage names its own call when it restarts an Agent. That
            // alias is valid on the start, on its already recorded task, or
            // when it is that SendMessage call: a resumed run's start need not
            // name it, but its receipt does.
            if reported.is_some_and(|tool| {
                tool != owner
                    && (self.agent_tool(tool)
                        || (!started
                            && !self.unique_tool_kind(tool, ToolKind::SendMessage)
                            && !bindings().any(|(known, _)| known == tool)))
            }) {
                return Err(());
            }
            // A task can arrive before its Agent tool. Retain its bounded
            // lifecycle binding without inventing that Agent's presentation.
            return Ok(Some(owner.to_owned()));
        }
        let Some(tool) = reported.filter(|tool| self.agent_tool(tool)) else {
            return Ok(None);
        };
        // A launch acknowledgement's agentId need not match the task ID that
        // later reports on it. While the reported Agent is still running in the
        // background, that acknowledgement alone does not contradict its tool.
        if !started
            && (self
                .agent_task_calls
                .iter()
                .any(|(known, bound)| known == tool && bound != task)
                || (!self.background_agents.contains(tool)
                    && self
                        .agent_calls
                        .iter()
                        .any(|(bound, known)| known == tool && bound != task)))
        {
            return Err(());
        }
        Ok(Some(tool.to_owned()))
    }

    /// Shared live-text/system lifecycle reducer. A terminal receipt preserves
    /// an earlier stop; only an actual task_started can restart that owner.
    pub(super) fn update_task_agent(
        &mut self,
        task: &str,
        owner: Option<&str>,
        started: bool,
        ended: Option<ToolStatus>,
        status: ToolStatus,
        detail: Option<&str>,
        step: &mut Step,
    ) -> ToolStatus {
        let Some(tool) = owner else { return status };
        // The level ended this agent unseen; its notice now says how it went.
        let reported = (started || ended.is_some_and(|ended| ended != ToolStatus::Ended))
            && self
                .unreported_agents
                .iter()
                .position(|known| known == tool)
                .and_then(|index| self.unreported_agents.remove(index))
                .is_some();
        let background = self.background_agents.contains(tool)
            || self
                .agent_calls
                .iter()
                .any(|(agent, known)| agent == task && known == tool);
        if ended == Some(ToolStatus::Waiting) {
            if self.ended_agent(tool) == Some(ToolStatus::Stopped) {
                return ToolStatus::Stopped;
            }
            // It's alive, so it stays background work that a Stop ends and that
            // a later notice settles, whatever an earlier notice said.
            self.tasks.retain(|running| running != task);
            self.ended_agents.retain(|(known, _)| known != tool);
            self.background_agents.insert(tool.into());
            if self.agent_tool(tool) || background {
                step.events.push(subagent_status(
                    tool.into(),
                    ToolStatus::Waiting,
                    detail,
                    true,
                ));
            }
            return ToolStatus::Waiting;
        }
        let status = if started {
            self.ended_agents.retain(|(known, _)| known != tool);
            if self
                .tools
                .get(&ScopedId::new(None, tool))
                .and_then(|tool| tool.status)
                .is_some_and(|status| status != ToolStatus::Running)
                && !self.restarted_agents.iter().any(|known| known == tool)
            {
                self.restarted_agents.push_back(tool.into());
                if self.restarted_agents.len() > MAX_TOOLS {
                    self.restarted_agents.pop_front();
                }
            }
            ToolStatus::Running
        } else if ended.is_some() && self.ended_agent(tool) == Some(ToolStatus::Stopped) {
            ToolStatus::Stopped
        } else if ended.is_none()
            && let Some(prior) = self.ended_agent(tool)
        {
            // A late progress frame doesn't reopen what has ended.
            prior
        } else {
            status
        };
        if !started && ended.is_some() {
            self.tasks.retain(|running| running != task);
            self.task_ended(task, status);
            if self.ended_agent(tool) != Some(ToolStatus::Stopped) {
                self.ended_agents.retain(|(known, _)| known != tool);
                self.ended_agents.push_back((tool.into(), status));
                if self.ended_agents.len() > MAX_TOOLS {
                    self.ended_agents.pop_front();
                }
            }
        }
        // The child's own result already settled this Agent with its exact
        // diagnostic. Repeating the same terminal status would clear it.
        let settled = !started
            && !reported
            && ended.is_some()
            && !self.background_agents.contains(tool)
            && !self.restarted_agents.iter().any(|known| known == tool)
            && self
                .tools
                .get(&ScopedId::new(None, tool))
                .and_then(|tool| tool.status)
                == Some(status);
        if !settled
            && (self.agent_tool(tool) || background)
            && (background || started || ended.is_some())
        {
            step.events.push(Event::Subagent {
                model: None,
                waiting: None,
                // A new run or a sign of life replaces what the last run said.
                detail: detail.map(str::to_owned).or_else(|| {
                    (started || reported || self.waiting_agents.contains(tool)).then(String::new)
                }),
                id: tool.into(),
                kind: String::new(),
                description: String::new(),
                status: Some(status),
                background: background.then_some(true),
            });
            if background && status == ToolStatus::Running {
                self.background_agents.insert(tool.into());
            } else if status != ToolStatus::Running {
                self.background_agents.remove(tool);
                self.restarted_agents.retain(|known| known != tool);
            }
        }
        status
    }

    /// A notice naming a call its task has since moved on from describes the
    /// earlier run, not the one now going.
    pub(super) fn notice_predates_restart(&self, reported: &str, task: &str) -> bool {
        let newest = self
            .agent_task_calls
            .iter()
            .rev()
            .find(|(_, known)| known == task)
            .map(|(tool, _)| tool.as_str());
        newest.is_some_and(|newest| newest != reported)
            && self
                .agent_task_calls
                .iter()
                .any(|(tool, known)| tool == reported && known == task)
    }

    /// Mark a task's own row, if it has one, as ended. A stop stays a stop.
    pub(super) fn settle_task_row(&mut self, task: &str, status: ToolStatus, step: &mut Step) {
        let id = format!("claude-task:{task}");
        let visible = self.visible_task_rows.contains(&id);
        let key = ScopedId::new(None, &id);
        // A Bash task's row is a command; an agent's or workflow's is a tool.
        if let Some(tool) = self.tools.get_mut(&key)
            && let Some(current) = &mut tool.status
        {
            if *current != ToolStatus::Stopped {
                *current = status;
            }
            let status = *current;
            if visible {
                step.events.push(
                    tool.load(&self.tool_bodies)
                        .map_or_else(|| key.settlement(status, None, None), Event::Item),
                );
            }
        }
    }

    /// Claude Code can report a finished task only as a user-role notification.
    /// Settle what it names, so that a session which never receives the
    /// `system` form does not show that task running forever.
    pub(super) fn settle_live_notifications(&mut self, frame: &Value, step: &mut Step) {
        let Some(content) = recorded_notification(frame) else {
            return;
        };
        for (tool, outcome) in notified_calls(&content) {
            if self.task_call(&tool).is_some() {
                self.settle_task_call(&tool, outcome, step);
            }
        }
        for (reported, task, notice) in live_notifications(&content) {
            if task.is_empty() {
                continue;
            }
            let (status, detail) = match notice {
                TaskNotice::Ended(status) => (status, None),
                TaskNotice::Elsewhere => (ToolStatus::Stopped, Some(REPORTS_ELSEWHERE)),
                TaskNotice::Waiting => (ToolStatus::Waiting, Some(WAITING_ON_BACKGROUND)),
                TaskNotice::Running => (ToolStatus::Running, None),
            };
            // Only an Agent's notice settles its Agent, and a contradictory
            // identity settles nothing. Other tasks, such as a Monitor, notify
            // while they still run, and an unmatched advisory stays a Delivery.
            let owner = match self.task_agent(
                &task,
                (!reported.is_empty()).then_some(reported.as_str()),
                false,
            ) {
                Ok(Some(owner)) => owner,
                Ok(None) => {
                    // A Bash or workflow task has no Agent to settle, only its row.
                    if status != ToolStatus::Running {
                        self.tasks.retain(|running| running != &task);
                        self.task_ended(&task, status);
                        self.settle_task_row(&task, status, step);
                    }
                    continue;
                }
                Err(()) => continue,
            };
            if self.notice_predates_restart(&reported, &task) {
                continue;
            }
            // A check-in about work already running changes nothing, unless
            // the Agent was last reported as waiting: then it has resumed.
            let running = notice == TaskNotice::Running;
            if running && !self.waiting_agents.contains(&owner) {
                continue;
            }
            let id = format!("claude-task:{task}");
            let key = ScopedId::new(None, &id);
            let failure_detail = (status == ToolStatus::Failed).then(|| {
                let element = notification_elements(&content).into_iter().find(|element| {
                    notification_tasks(element)
                        .iter()
                        .any(|known| known == &task)
                });
                element
                    .map(notification_failure_detail)
                    .unwrap_or_else(|| "The agent failed without reporting a reason".into())
            });
            let status = self.update_task_agent(
                &task,
                Some(&owner),
                false,
                (!running).then_some(status),
                status,
                failure_detail.as_deref().or(detail),
                step,
            );
            if !running {
                self.tasks.retain(|running| running != &task);
                self.task_ended(&task, status);
            }
            let represented = self.agent_tool(&owner);
            if let Some(tool) = self.tools.get_mut(&key)
                && tool.kind == ToolKind::Tool
            {
                tool.status = Some(status);
                if represented {
                    if self.visible_task_rows.remove(&id) {
                        step.events.push(Event::ItemsRemoved { ids: vec![id] });
                    }
                } else if self.visible_task_rows.contains(&id) {
                    step.events.push(
                        tool.load(&self.tool_bodies)
                            .map_or_else(|| key.settlement(status, None, None), Event::Item),
                    );
                }
            }
        }
    }

    /// Keep the waiting set in step with what this frame reported, and treat
    /// anything a waiting agent's own conversation produced as it resuming.
    pub(super) fn reconcile_waiting_agents(&mut self, step: &mut Step) {
        let mut resumed = Vec::new();
        for event in &step.events {
            match event {
                Event::Subagent {
                    id,
                    status: Some(status),
                    ..
                } => {
                    resumed.retain(|known| known != id);
                    if *status == ToolStatus::Waiting {
                        self.waiting_agents.insert(id.clone());
                    } else {
                        self.waiting_agents.remove(id);
                    }
                }
                Event::SubagentItem { id, .. } | Event::SubagentTextDelta { id, .. }
                    if self.waiting_agents.contains(id) && !resumed.contains(id) =>
                {
                    resumed.push(id.clone());
                }
                _ => {}
            }
        }
        for id in resumed {
            self.waiting_agents.remove(&id);
            step.events
                .push(subagent_status(id, ToolStatus::Running, Some(""), true));
        }
    }

    pub(super) fn is_superseded(&self, tool: &str) -> bool {
        self.superseded_agents.iter().any(|known| known == tool)
    }

    pub(super) fn agent_call(&mut self, agent: &str, tool: &str) -> Option<String> {
        if self.is_superseded(tool) {
            return None;
        }
        let previous = self
            .agent_calls
            .iter()
            .rev()
            .find(|(known, old)| known == agent && old != tool)
            .map(|(_, old)| old.clone());
        if let Some(previous) = &previous {
            self.superseded_agents.push_back(previous.clone());
            if self.superseded_agents.len() > MAX_TOOLS {
                self.superseded_agents.pop_front();
            }
            self.background_agents.remove(previous);
            self.waiting_agents.remove(previous);
            self.restarted_agents.retain(|known| known != previous);
            self.ended_agents.retain(|(known, _)| known != previous);
            self.ended_agents
                .push_back((previous.clone(), ToolStatus::Ended));
            let prior_tasks = self
                .agent_task_calls
                .iter()
                .filter(|(known, _)| known == previous)
                .map(|(_, task)| task.clone())
                .collect::<Vec<_>>();
            self.agent_task_calls.retain(|(known, _)| known != previous);
            for task in prior_tasks {
                if !self.agent_task_calls.iter().any(|(known, _)| known == tool) {
                    self.agent_task_calls.push_back((tool.into(), task));
                }
            }
        }
        self.agent_calls.retain(|(known, _)| known != agent);
        self.agent_calls.push_back((agent.into(), tool.into()));
        if self.agent_calls.len() > MAX_TOOLS {
            self.agent_calls.pop_front();
        }
        previous
    }
    pub(super) fn ended_agent(&self, tool: &str) -> Option<ToolStatus> {
        self.ended_agents
            .iter()
            .find(|(known, _)| known == tool)
            .map(|(_, status)| *status)
    }
    pub(super) fn track_carrier(&mut self, carrier: &str, ids: Vec<String>, parent: Option<&str>) {
        if !self.carrier_items.contains_key(carrier) {
            self.carrier_order.push_back(carrier.into());
        }
        self.carrier_items.insert(carrier.into(), ids);
        if let Some(parent) = parent {
            self.carrier_parent.insert(carrier.into(), parent.into());
        }
        while self.carrier_order.len() > 2048 {
            if let Some(old) = self.carrier_order.pop_front() {
                self.carrier_items.remove(&old);
                self.carrier_parent.remove(&old);
                self.carrier_offsets.remove(&old);
            }
        }
    }
    /// Settles the calls a stop cut short in the conversation `parent`
    /// names: those its last results refused, which the stop's record shows
    /// were stopped rather than declined, and, in the main conversation,
    /// every call still running in the foreground, which a stopped turn
    /// leaves without a result, with the calls running inside a foreground
    /// agent it stops. A call running in the background outlives the turn
    /// and reports its own end.
    pub(super) fn settle_stopped_calls(&mut self, parent: Option<&str>, step: &mut Step) {
        let scope = parent.filter(|id| !id.is_empty());
        let (mut settled, other): (Vec<ScopedId>, _) = std::mem::take(&mut self.refused_calls)
            .into_iter()
            .partition(|key| key.parent.as_deref() == scope);
        self.refused_calls = other;
        if scope.is_none() {
            let is_agent = |key: &ScopedId| {
                self.tools
                    .get(key)
                    .is_some_and(|item| item.kind == ToolKind::Agent)
            };
            let mut conversations = vec![None::<String>];
            let mut searched = HashSet::new();
            while let Some(conversation) = conversations.pop() {
                if !searched.insert(conversation.clone()) {
                    continue;
                }
                for key in self.tool_order.iter().chain(&self.agent_order) {
                    if key.parent == conversation
                        && !settled.contains(key)
                        && !self.launches.contains(key)
                        && !self.background_agents.contains(&key.id)
                        && self
                            .tools
                            .get(key)
                            .is_some_and(|item| item.status == Some(ToolStatus::Running))
                    {
                        settled.push(key.clone());
                    }
                }
                conversations.extend(
                    settled
                        .iter()
                        .filter(|key| key.parent == conversation && is_agent(key))
                        .map(|key| Some(key.id.clone())),
                );
            }
        }
        for key in settled {
            let Some(tool) = self.tools.get_mut(&key) else {
                continue;
            };
            if !matches!(tool.status, Some(ToolStatus::Denied | ToolStatus::Running)) {
                continue;
            }
            tool.status = Some(ToolStatus::Stopped);
            if tool.kind == ToolKind::Agent {
                step.events.push(subagent_status(
                    key.id.clone(),
                    ToolStatus::Stopped,
                    None,
                    false,
                ));
            }
            if let Some(item) = tool.load(&self.tool_bodies) {
                step.events.push(match key.parent {
                    Some(parent) => Event::SubagentItem { id: parent, item },
                    None => Event::Item(item),
                });
            } else {
                step.events
                    .push(key.settlement(ToolStatus::Stopped, None, None));
            }
        }
    }
    pub(super) fn update_usage(&mut self, value: &Value, step: &mut Step) {
        if !value.is_object() {
            return;
        }
        if let Some(n) = value["input_tokens"].as_u64() {
            self.usage.input_tokens = n;
            self.cache_read_tokens = value["cache_read_input_tokens"].as_u64().unwrap_or(0);
            self.cache_write_tokens = value["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        }
        if let Some(n) = value["output_tokens"].as_u64() {
            self.usage.output_tokens = n;
        }
        self.usage.context_tokens = self
            .usage
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        step.events.push(Event::Usage(self.usage.clone()));
    }
    /// A live `message_start` of the main conversation: its request started
    /// about now, and its usage says how much of the prompt the cache served
    /// and how long what it wrote to the cache lasts.
    pub(super) fn observe_request(&self, usage: &Value, step: &mut Step) {
        use chat::prompt_cache::Evidence;
        step.events.push(Event::PromptCache(Evidence::Request));
        if let Some(input) = usage["input_tokens"].as_u64() {
            step.events.push(Event::PromptCache(Evidence::Read {
                prompt: input
                    .saturating_add(self.cache_read_tokens)
                    .saturating_add(self.cache_write_tokens),
                cached: self.cache_read_tokens,
            }));
        }
        // Claude Code writes to a one-hour cache on a subscription and to a
        // five-minute one otherwise, such as in overage. A request that
        // writes to both keeps its newest context only as long as the shorter.
        let written = |key: &str| usage["cache_creation"][key].as_u64().unwrap_or(0) > 0;
        let ttl_ms = if written("ephemeral_5m_input_tokens") {
            Some(5 * 60 * 1000)
        } else if written("ephemeral_1h_input_tokens") {
            Some(60 * 60 * 1000)
        } else {
            None
        };
        if let Some(ttl_ms) = ttl_ms {
            step.events
                .push(Event::PromptCache(Evidence::Written { ttl_ms }));
        }
    }
    pub(super) fn retract(&mut self, value: &Value, step: &mut Step) -> Result<(), String> {
        let Some(carriers) = value.as_array() else {
            return Ok(());
        };
        let mut ids = Vec::new();
        let mut child_ids: HashMap<String, Vec<String>> = HashMap::new();
        for carrier in carriers {
            let carrier = carrier
                .as_str()
                .ok_or("Claude supersedes contains a non-string ID")?;
            if self.retracted.contains(carrier) {
                continue;
            }
            let Some(items) = self.carrier_items.get(carrier) else {
                // A retraction is presentation fidelity, not correctness: a carrier that
                // aged out of the correlation window must never end the conversation.
                step.events.push(Event::Error {
                    message: "Claude retracted a message outside the retained correlation window; its original text stays displayed until the session is reloaded".into(),
                    fatal: false,
                });
                self.remember_retracted(carrier);
                continue;
            };
            if let Some(parent) = self.carrier_parent.get(carrier) {
                child_ids
                    .entry(parent.clone())
                    .or_default()
                    .extend(items.iter().cloned());
            } else {
                ids.extend(items.iter().cloned());
            }
            self.remember_retracted(carrier);
        }
        // A held stop notice that Claude Code took back must not be drawn
        // later.
        if self
            .held_stop_notice
            .as_ref()
            .is_some_and(|held| ids.contains(&held.marker.id))
        {
            self.held_stop_notice = None;
        }
        for (parent, removed) in std::iter::once((None, &ids)).chain(
            child_ids
                .iter()
                .map(|(parent, ids)| (Some(parent.as_str()), ids)),
        ) {
            for id in removed {
                let key = ScopedId::new(parent, id);
                self.forget_tool(&key);
            }
            self.streams.remove_items(parent.unwrap_or(""), removed);
        }
        if !ids.is_empty() {
            step.events.push(Event::ItemsRemoved { ids });
        }
        for (id, ids) in child_ids {
            step.events.push(Event::SubagentItemsRemoved { id, ids });
        }
        Ok(())
    }
    /// Claude can stream a task's ending again when it attaches the queued
    /// notification to the turn. Keep the first delivery across the two
    /// sources, while each frame still runs its own lifecycle updates.
    pub(super) fn show_task_ending(
        &mut self,
        task: &str,
        status: ToolStatus,
        run: &str,
        tool: &str,
        source: TaskNotificationSource,
        fresh: bool,
    ) -> bool {
        let matches = |ending: &DeliveredTaskEnding| {
            ending.task == task && ending.status == status && ending.same_run(run, tool)
        };
        let pause = status == ToolStatus::Waiting;
        if pause {
            // A run can pause more than once. Pair the two sources for each
            // pause so the next one can arrive from either source.
            if let Some(index) = self
                .delivered_task_endings
                .iter()
                .position(|ending| matches(ending) && ending.source != source)
            {
                self.delivered_task_endings.remove(index);
                return false;
            }
        } else if let Some(index) = self.delivered_task_endings.iter().rposition(matches) {
            let first = &self.delivered_task_endings[index];
            if first.source == source {
                return true;
            }
            let run = if run.is_empty() { &first.run } else { run }.to_owned();
            let tool = if tool.is_empty() { &first.tool } else { tool }.to_owned();
            // Once both copies of the final report have arrived, retire
            // older unmatched pauses for its run. Leave newer receipts in
            // place in case the task has already resumed.
            let mut before_final = index;
            self.delivered_task_endings.retain(|ending| {
                let earlier = before_final > 0;
                before_final = before_final.saturating_sub(1);
                !(earlier
                    && ending.task == task
                    && ending.status == ToolStatus::Waiting
                    && ending.same_run(&run, &tool))
            });
            return false;
        }
        if fresh {
            let current = !self.notice_predates_restart(tool, task);
            self.delivered_task_endings.push_back(DeliveredTaskEnding {
                task: task.into(),
                status,
                run: run.into(),
                tool: tool.into(),
                source,
                current,
            });
            if self.delivered_task_endings.len() > MAX_TOOLS {
                // Keep the order for final-pair cleanup, but let a pause
                // evict only another pause and a final only another final.
                let mut same_kind = self
                    .delivered_task_endings
                    .iter()
                    .enumerate()
                    .filter(|(_, ending)| (ending.status == ToolStatus::Waiting) == pause);
                if let Some((oldest, _)) = same_kind.next()
                    && same_kind.count() >= MAX_TOOLS
                {
                    self.delivered_task_endings.remove(oldest);
                }
            }
        }
        true
    }

    /// Records a hand-back's sender, and reduces the notification of an agent
    /// that already handed its report back to a notice, so the report is
    /// shown once. A hand-back is the one report without a summary; a
    /// notification's always has one.
    pub(super) fn deduplicate(&mut self, delivery: &mut ItemContent) {
        if let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = delivery
            && *kind == DeliveryKind::Report
            && !sender.is_empty()
        {
            if summary.is_empty() {
                if !self.handed_back.contains(sender) {
                    self.handed_back.push_back(sender.clone());
                }
                if self.handed_back.len() > MAX_TOOLS {
                    self.handed_back.pop_front();
                }
            } else if from.is_empty()
                && let Some(index) = self.handed_back.iter().position(|known| known == sender)
            {
                // The harness may notify of an agent again, once it is sent
                // more work; the report that work ends in is a new one.
                self.handed_back.remove(index);
                *kind = DeliveryKind::Notice;
                body.clear();
            }
        }
    }

    /// Keep a replay of a retracted carrier hidden. The oldest are forgotten
    /// first; one replayed that late reappears instead of ending the session.
    pub(super) fn remember_retracted(&mut self, carrier: &str) {
        if self.retracted.insert(carrier.into()) {
            self.retracted_order.push_back(carrier.into());
        }
        while self.retracted_order.len() > 2048 {
            if let Some(old) = self.retracted_order.pop_front() {
                self.retracted.remove(&old);
            }
        }
    }
}
