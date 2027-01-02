use super::*;

/// The blocking failure kind of a main-turn error report that should hold the
/// queue instead of auto-advancing the next buffered prompt.
pub(super) fn blocking_turn_failure(report: &str) -> Option<chat::failure::FailureKind> {
    chat::failure::Failure::parse(Provider::Claude, report)
        .map(|failure| failure.kind)
        .filter(|kind| {
            matches!(
                kind,
                chat::failure::FailureKind::Authentication
                    | chat::failure::FailureKind::AccountLimit
                    | chat::failure::FailureKind::NoAllowance
            )
        })
}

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

    /// Whether a project that is off has `rule` among what it forbids.
    pub(super) fn limits_with(&self, behavior: chat::PermissionBehavior, rule: &str) -> bool {
        self.limits
            .get("permissions")
            .and_then(|permissions| permissions[behavior.as_str()].as_array())
            .is_some_and(|rules| rules.iter().any(|known| known == rule))
    }

    /// The permission settings as the chat shows them. What a project that is
    /// off forbids is the project's there, though Claude Code has it from the
    /// launch, as it has the chat's own rules.
    pub(super) fn shown_permissions(
        &self,
        settings: &chat::PermissionSettings,
    ) -> chat::PermissionSettings {
        let mut settings = settings.clone();
        for rule in &mut settings.rules {
            if rule.source == super::super::claude_permissions::FLAG_SOURCE
                && self.limits_with(rule.behavior, &rule.rule)
            {
                rule.source = "projectSettings".into();
            }
        }
        settings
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

    /// The `events` replaying subagents' transcripts read as history: each
    /// one's items once, as they last stood, and a step left running stopped
    /// as [`Self::stop_earlier_steps`] has it, unless the subagent itself may
    /// still be running.
    pub(super) fn earlier_children(&self, events: Vec<Event>) -> Vec<Event> {
        let mut children: Vec<(String, Vec<Event>)> = Vec::new();
        let mut rest = Vec::new();
        for event in events {
            let (id, event) = match event {
                Event::SubagentItem { id, item } => (id, Event::Item(item)),
                Event::ToolSettlement {
                    parent: Some(id),
                    id: item,
                    status,
                    exit_code,
                    detail,
                } => (
                    id,
                    Event::ToolSettlement {
                        parent: None,
                        id: item,
                        status,
                        exit_code,
                        detail,
                    },
                ),
                event => {
                    // What a later record took back is no longer the child's.
                    if let Event::SubagentItemsRemoved { id, ids } = &event
                        && let Some((_, events)) =
                            children.iter_mut().find(|(child, _)| child == id)
                    {
                        events.retain(
                            |event| !matches!(event, Event::Item(item) if ids.contains(&item.id)),
                        );
                    }
                    rest.push(event);
                    continue;
                }
            };
            match children.iter_mut().find(|(child, _)| *child == id) {
                Some((_, events)) => events.push(event),
                None => children.push((id, vec![event])),
            }
        }
        rest.extend(children.into_iter().map(|(id, events)| {
            let mut items = settled(events);
            if !self.background_agents.contains(&id) {
                self.stop_earlier_steps(&mut items);
            }
            Event::SubagentHistory { id, items }
        }));
        rest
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
            if let chat::OpeningTitle::Prompt(request) = &title {
                self.naming.observe(request);
            }
            step.events.push(Event::OpeningTitle(title));
        }
    }

    pub(super) fn control(&mut self, request: Value) -> Result<Step, String> {
        if self.controls.len() >= MAX_PENDING {
            return Err("Too many pending Claude control operations".into());
        }
        self.write_control(request)
    }

    /// Writes `request` past the limit [`Self::control`] keeps, for one that
    /// must not be refused and is bounded otherwise.
    fn write_control(&mut self, mut request: Value) -> Result<Step, String> {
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
        wire.remove("_cagents_session");
        wire.remove("_cagents_side");
        wire.remove("_cagents_restore_setting");
        wire.remove("_cagents_hold");
        wire.remove("_cagents_task");
        wire.remove(restart::CHOSEN);
        wire.remove(login::CHECKS);
        Ok(Step {
            writes: vec![json!({"type":"control_request","request_id":id,"request":request})],
            ..Step::default()
        })
    }

    /// Whether a permission settings read or change is still waiting on
    /// Claude. One unanswered past [`PERMISSION_READ_GRACE`] is retired, so a
    /// lost reply cannot hold the settings back for good; should it come
    /// after all, its request is no longer known and it is passed over.
    /// A change goes on waiting while Claude has yet to answer for
    /// [`BYPASS`], which must not be entered without it.
    pub(super) fn asking_permissions(&mut self, step: &mut Step) -> bool {
        if !self.controls.values().any(permission_control) {
            return false;
        }
        if self
            .permissions_asked
            .is_some_and(|at| at.elapsed() < PERMISSION_READ_GRACE)
            || (self.bypass_asked() && self.controls.values().any(changes_permissions))
        {
            return true;
        }
        self.retire_permission_requests(step);
        false
    }

    /// Gives up on the answer to a permission settings read or change. A
    /// change it carried is reported as unconfirmed in `step`, rather than
    /// dropped unsaid.
    pub(super) fn retire_permission_requests(&mut self, step: &mut Step) {
        let mut changed = false;
        self.controls.retain(|_, request| {
            let retired = permission_control(request);
            if retired {
                changed |= changes_permissions(request);
                self.unconfirmed_permissions
                    .extend(sent_permission_change(request));
            }
            !retired
        });
        self.permissions_asked = None;
        if changed {
            // Claude may have made the change all the same, so the next one
            // starts from a fresh read.
            self.permissions = None;
            step.events.push(Event::Error {
                message: chat::failure::permission::change_unconfirmed(),
                fatal: false,
            });
        }
        if changed || !self.unconfirmed_permissions.is_empty() {
            self.withdraw_unconfirmed(step);
        }
    }

    /// Notes when `mode` was asked of Claude, keeping the earlier time if the
    /// same mode is already pending so retries don't push the grace out.
    pub(super) fn note_mode_asked(&mut self, mode: &str) {
        if self
            .mode_asked
            .as_ref()
            .is_some_and(|(asked, _)| asked == mode)
            && self.controls.values().any(|request| {
                request["subtype"] == "set_permission_mode" && request["mode"] == mode
            })
        {
            return;
        }
        self.mode_asked = Some((mode.to_owned(), Instant::now()));
    }

    /// Updates `mode_asked` after a `set_permission_mode` control response.
    pub(super) fn sync_mode_asked(&mut self) {
        let current = self
            .mode_asked
            .as_ref()
            .map(|(mode, _)| mode.as_str())
            .filter(|mode| {
                self.controls.values().any(|request| {
                    request["subtype"] == "set_permission_mode" && request["mode"] == *mode
                })
            });
        if current.is_some() {
            return;
        }
        self.mode_asked = self
            .controls
            .values()
            .find(|request| request["subtype"] == "set_permission_mode")
            .and_then(|request| request["mode"].as_str())
            .map(|mode| (mode.to_owned(), Instant::now()));
    }

    /// Restarts the at-rest reply grace when a turn ends while a mode change
    /// is still pending, so time spent in the turn doesn't count against it.
    pub(super) fn refresh_mode_asked(&mut self) {
        if let Some((_, at)) = &mut self.mode_asked {
            *at = Instant::now();
        }
    }

    /// Whether an unanswered `set_permission_mode` may still be answered soon.
    /// Once Claude has had [`MODE_REPLY_GRACE`] at rest, it no longer holds up
    /// closing or retiring the chat.
    pub(super) fn mode_reply_pending(&self) -> bool {
        self.controls
            .values()
            .any(|request| request["subtype"] == "set_permission_mode")
            && (!self.ready
                || self.activity.is_busy()
                || self
                    .mode_asked
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() < MODE_REPLY_GRACE))
    }

    /// When a long-unanswered `set_permission_mode` at rest is pruned from
    /// `controls` so it cannot accumulate toward [`MAX_PENDING`].
    pub(super) fn stale_mode_deadline(&self) -> Option<Instant> {
        if !self.ready || self.activity.is_busy() {
            return None;
        }
        self.controls
            .values()
            .any(|request| request["subtype"] == "set_permission_mode")
            .then_some(
                self.mode_asked
                    .as_ref()
                    .map(|(_, at)| *at + PERMISSION_READ_GRACE),
            )
            .flatten()
    }

    /// Whether the settings the chat was saved with may still have to go back
    /// to Claude, as from its start on. The settings are read and changed
    /// only once those are back.
    pub(super) fn restoring_settings(&self) -> bool {
        !self.restore_settings.is_empty()
            || self.controls.values().any(|request| {
                string(request, "subtype") == "initialize"
                    || request["_cagents_restore_setting"] == true
            })
    }

    /// Settles a permission settings read or change that Claude answered with
    /// a failure. What the last read reported stays in the panel.
    pub(super) fn permission_request_failed(
        &mut self,
        request: &Value,
        reason: &str,
        step: &mut Step,
    ) {
        self.permissions_asked = None;
        // Claude had taken a change it was asked to confirm.
        if string(request, "subtype") == "get_settings" {
            self.unconfirmed_permissions
                .extend(sent_permission_change(request));
        }
        step.events.push(Event::Error {
            message: permission_failure(request, reason),
            fatal: false,
        });
        if changes_permissions(request) || !self.unconfirmed_permissions.is_empty() {
            self.withdraw_unconfirmed(step);
        }
    }

    /// Keeps a change that `snapshot` shows, so that the chat has it when it
    /// comes back.
    pub(super) fn keep_permission_change(
        &mut self,
        snapshot: &super::super::claude_permissions::Snapshot,
        update: &chat::PermissionSettingsUpdate,
    ) {
        let (key, value) = snapshot.flag_setting(update);
        self.settings.flags.insert(key.into(), value);
        // One that a project that is off forbids too is now also the chat's.
        if let chat::PermissionSettingsUpdate::AddRule { behavior, rule } = update
            && self.limits_with(*behavior, rule)
        {
            self.added_rules.push((*behavior, rule.clone()));
        }
    }

    pub(super) fn ask_permissions(&mut self, request: Value) -> Result<Step, String> {
        let step = self.control(request)?;
        self.permissions_asked = Some(Instant::now());
        Ok(step)
    }

    pub(super) fn restore_next_setting(&mut self, step: &mut Step) -> Result<(), String> {
        if self.restore_settings.is_empty() && self.chosen_mode_asked() {
            // Nothing is sent before Claude answers for the mode it is to run
            // in; see [`Self::chosen_mode_answered`].
            return Ok(());
        }
        if let Some(mut request) = self.restore_settings.pop_front() {
            let mode = (request["subtype"] == "set_permission_mode")
                .then(|| request["mode"].as_str().map(str::to_owned))
                .flatten();
            request["_cagents_restore_setting"] = json!(true);
            step.writes.extend(self.control(request)?.writes);
            if let Some(mode) = mode {
                self.note_mode_asked(&mode);
            }
        } else {
            self.ready = true;
            self.refresh_mode_asked();
            step.events.push(Event::Ready(true));
            if std::mem::take(&mut self.permissions_wanted) {
                let read = self.ask_permissions(json!({"subtype":"get_settings"}))?;
                step.writes.extend(read.writes);
            }
            // The initialize reply proves --resume loaded this exact
            // conversation, or --session-id took the ID of one that is gone.
            // Publish it after restoring its settings.
            if (self.resumed || self.begins_anew)
                && let Some(id) = &self.session_id
            {
                step.events.push(Event::Session {
                    id: id.clone(),
                    title: None,
                });
            }
            if self.resumed {
                self.observe_title(step);
            } else {
                step.events.push(Event::OpeningHistoryComplete);
            }
            self.check_reopened_login(step);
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
    pub(super) fn mark_context_usage_stale(&mut self) {
        self.context_usage_stale = true;
        self.context_usage_retry_at = None;
        self.context_usage_retries = 0;
    }

    pub(super) fn clear_context_usage_retry(&mut self) {
        self.context_usage_retry_at = None;
        self.context_usage_retries = 0;
    }

    pub(super) fn schedule_context_usage_retry(&mut self) {
        if self.usage.context_budget() > 0 {
            self.clear_context_usage_retry();
            return;
        }
        if let Some(&delay) =
            CONTEXT_USAGE_RETRY_DELAYS.get(usize::from(self.context_usage_retries))
        {
            self.context_usage_retries += 1;
            self.context_usage_retry_at = Some(Instant::now() + delay);
        } else {
            self.context_usage_retry_at = None;
        }
    }

    pub(super) fn observe_context_model(&mut self, model: &str, step: &mut Step) {
        if model.is_empty() || model == "<synthetic>" {
            return;
        }
        let model = self.resolved.get(model).map_or(model, String::as_str);
        let previous = self.context_model.as_deref().or(self.running.as_deref());
        let invalidated = previous.map_or(
            self.usage.context_limit != 0 || self.usage.compact_limit.is_some(),
            |previous| previous != model,
        );
        let new_model = (self.context_model.as_deref() != Some(model)).then(|| model.to_owned());
        if invalidated {
            self.mark_context_usage_stale();
            self.context_result_window = None;
            self.usage.context_limit = 0;
            self.usage.compact_limit = None;
            step.events.push(Event::ContextBudgetInvalidated);
        }
        if let Some(model) = new_model {
            self.context_model = Some(model);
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
        if self.usage.context_budget() > 0 {
            self.clear_context_usage_retry();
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
            // background agents run under, so it stops them with the turn,
            // unless the request asks a release that can to spare them.
            interrupt_stops_background: !self.spares_background,
            send_queued_now: self.async_input && self.send_now_advertised,
            // Between turns Claude Code starts what it has queued by itself,
            // so only what a Stop took out of there waits for the reader.
            queue_holds: self.holds_for_reader(),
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
    /// Everything waiting, as the reader sees it: while held for the reader,
    /// cancelled steers and in-flight steers precede queued next-turn items in
    /// FIFO order; otherwise in-flight wire messages (`NextStep` steers or
    /// flushed Send-now items) precede locally buffered `NextTurn` messages.
    pub(super) fn queue_listing(&self) -> Event {
        let messages = if self.held_state.is_held_for_reader() {
            self.held
                .iter()
                .map(|held| &held.input.preview)
                .filter(|message| message.delivery == chat::QueueDelivery::NextStep)
                .chain(
                    self.queued
                        .iter()
                        .filter(|message| message.delivery == chat::QueueDelivery::NextStep),
                )
                .chain(
                    self.queued
                        .iter()
                        .filter(|message| message.delivery != chat::QueueDelivery::NextStep),
                )
                .chain(
                    self.held
                        .iter()
                        .map(|held| &held.input.preview)
                        .filter(|message| message.delivery != chat::QueueDelivery::NextStep),
                )
                .cloned()
                .collect()
        } else {
            self.queued
                .iter()
                .chain(self.held.iter().map(|held| &held.input.preview))
                .cloned()
                .collect()
        };
        Event::QueueChanged(messages)
    }

    /// Says what waits after `held` changed, and whether any of it does so
    /// for the reader.
    pub(super) fn publish_held(&mut self, step: &mut Step) {
        self.capabilities_dirty = false;
        step.events.push(Event::Capabilities(self.capabilities()));
        step.events.push(self.queue_listing());
    }

    /// Whether locally buffered messages wait to auto-advance into the next
    /// turn (neither held for the reader nor waiting for a restart).
    pub(super) fn has_next_turn_buffered(&self) -> bool {
        !self.held.is_empty() && self.held_state == BufferedState::NextTurn
    }

    /// Whether the conversation is clear to auto-advance the next locally
    /// buffered `NextTurn` message once the current turn ends.
    pub(super) fn can_auto_advance_buffered(&self) -> bool {
        self.has_next_turn_buffered()
            && self.pending.is_empty()
            && !self.awaiting_courier
            && !self.courier_held()
            && self.hand_over.is_none()
            && self.queued.is_empty()
            && self.deferred_attention.is_empty()
            && !self.restart_takes_queue()
    }

    /// Reserves the next locally buffered `NextTurn` message so the actor
    /// calls `prepare_queued_turn()` right after committing this step.
    pub(super) fn reserve_queued_turn(&mut self, step: &mut Step) -> bool {
        if !self.can_auto_advance_buffered() {
            return false;
        }
        self.queued_turn_reserved = true;
        self.status(true, "Claude is starting the next queued message", step);
        true
    }

    /// Pops and starts the first locally buffered `NextTurn` message via
    /// `PromptMode::Send`. If sending fails (for example, a missing retained
    /// attachment), keeps it held for the reader with an error and idle status.
    pub(super) fn start_next_buffered(&mut self, step: &mut Step) {
        if !self.has_next_turn_buffered() {
            return;
        }
        let held = self.held.remove(0);
        let first = held.input.recovery();
        let reuse_id = (!held.seen_by_provider)
            .then(|| uuid::Uuid::parse_str(&first.id).ok())
            .flatten();
        let is_user_prompt = !first.text.trim_start().starts_with('/');
        match self.submit_prompt(
            first.text,
            first.attachments,
            PromptMode::Send,
            false,
            reuse_id,
        ) {
            Ok(sent) => {
                if is_user_prompt {
                    self.turn_is_user_prompt = true;
                }
                self.next_held_turn = self.next_held_turn.wrapping_add(1).max(1);
                let seq = self.next_held_turn;
                self.staged_queue = Some((seq, held));
                step.writes.extend(sent.writes);
                // `Store::apply_queued_turn` requires `Event::QueueChanged` first.
                self.capabilities_dirty = false;
                step.events.push(self.queue_listing());
                step.events.push(Event::Capabilities(self.capabilities()));
                step.events.extend(sent.events);
                step.held_prompt = Some(super::super::HeldPrompt::Turn(seq));
            }
            Err(message) => {
                self.held.insert(0, held);
                self.held_state = BufferedState::ForReader;
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
                self.publish_held(step);
                self.status(false, "Claude turn complete", step);
            }
        }
    }

    /// Whether what waits does so for the reader: a Stop or blocking turn
    /// failure held locally buffered messages or is withdrawing an in-flight
    /// steer before the turn ends.
    pub(super) fn holds_for_reader(&self) -> bool {
        (!self.held.is_empty() && self.held_state.is_held_for_reader())
            || (self.activity.is_busy()
                && self
                    .submissions
                    .values()
                    .any(|submission| submission.hold.is_some_and(Hold::is_held_for_reader)))
    }

    /// Says whether what waits does so for the reader, where that is no longer
    /// what it `held` and `step` doesn't say so yet.
    pub(super) fn publish_hold_change(&mut self, held: bool, step: &mut Step) {
        let dirty = std::mem::take(&mut self.capabilities_dirty);
        let holds = self.holds_for_reader();
        let said = step.events.iter().rev().find_map(|event| match event {
            Event::Capabilities(capabilities) => Some(capabilities.queue_holds),
            _ => None,
        });
        if (dirty && said.is_none()) || said.unwrap_or(held) != holds {
            step.events.push(Event::Capabilities(self.capabilities()));
        }
    }

    /// Marks locally buffered messages as held for the reader, and asks Claude
    /// Code to withdraw any unconsumed in-flight wire messages ahead of a Stop
    /// or on a blocking turn failure. A message Claude Code has already
    /// started stays the turn it became and is never sent again.
    pub(super) fn hold_queue(&mut self) -> Result<Vec<Value>, String> {
        // One an earlier Stop is still getting back waits for this one too,
        // whatever the reader has written in between.
        for submission in self.submissions.values_mut() {
            if submission.hold.is_some() {
                submission.hold = Some(Hold::ForReader);
            }
        }
        if !self.held.is_empty() {
            self.held_state = BufferedState::ForReader;
        }
        self.take_from_queue(Hold::ForReader, |_| true)
    }

    /// Holds locally buffered messages for the reader and writes best-effort
    /// `cancel_async_message` requests into `step` for any in-flight wire
    /// steers.
    pub(super) fn hold_queue_for_reader(&mut self, step: &mut Step) -> Result<(), String> {
        let writes = self.hold_queue()?;
        step.writes.extend(writes);
        Ok(())
    }

    /// Marks locally buffered messages as held for a usage limit without
    /// downgrading `ForReader` (upgrading `NextTurn`, `ForRestart`, and
    /// `ForSignIn`), and asks Claude Code to withdraw any unconsumed in-flight
    /// wire messages with `Hold::ForUsageLimit`.
    pub(super) fn hold_for_usage_limit(&mut self) -> Result<Vec<Value>, String> {
        for submission in self.submissions.values_mut() {
            if matches!(
                submission.hold,
                Some(Hold::Released | Hold::ForRestart | Hold::ForSignIn)
            ) {
                submission.hold = Some(Hold::ForUsageLimit);
            }
        }
        if !self.held.is_empty() && self.held_state != BufferedState::ForReader {
            self.held_state = BufferedState::ForUsageLimit;
        }
        self.take_from_queue(Hold::ForUsageLimit, |_| true)
    }

    /// Holds locally buffered messages for a usage limit and writes
    /// best-effort `cancel_async_message` requests into `step` for any
    /// in-flight wire steers.
    pub(super) fn hold_queue_for_usage_limit(&mut self, step: &mut Step) -> Result<(), String> {
        let writes = self.hold_for_usage_limit()?;
        step.writes.extend(writes);
        Ok(())
    }

    /// Marks locally buffered messages as held for sign-in recovery without
    /// downgrading `ForReader` or `ForUsageLimit` (upgrading `NextTurn` and
    /// `ForRestart`), and asks Claude Code to withdraw any unconsumed in-flight
    /// wire messages with `Hold::ForSignIn`.
    pub(super) fn hold_for_sign_in(&mut self) -> Result<Vec<Value>, String> {
        for submission in self.submissions.values_mut() {
            if matches!(submission.hold, Some(Hold::Released | Hold::ForRestart)) {
                submission.hold = Some(Hold::ForSignIn);
            }
        }
        if !self.held.is_empty()
            && !matches!(
                self.held_state,
                BufferedState::ForReader | BufferedState::ForUsageLimit
            )
        {
            self.held_state = BufferedState::ForSignIn;
        }
        self.take_from_queue(Hold::ForSignIn, |_| true)
    }

    /// Holds locally buffered messages for sign-in recovery and writes
    /// best-effort `cancel_async_message` requests into `step` for any
    /// in-flight wire steers.
    pub(super) fn hold_queue_for_sign_in(&mut self, step: &mut Step) -> Result<(), String> {
        let writes = self.hold_for_sign_in()?;
        step.writes.extend(writes);
        Ok(())
    }

    /// Asks Claude Code for the queued messages `wanted` names, to `hold`
    /// them here once it lets go of them.
    pub(super) fn take_from_queue(
        &mut self,
        hold: Hold,
        wanted: impl Fn(&Submission) -> bool,
    ) -> Result<Vec<Value>, String> {
        let mut writes = Vec::new();
        for id in self
            .queued
            .iter()
            .map(|message| message.id.clone())
            .filter(|id| self.turn_prompt.as_deref() != Some(id.as_str()))
            .filter(|id| !self.taking_back(id))
            .filter(|id| {
                self.submissions
                    .get(id)
                    .is_none_or(|submission| submission.deferred.is_some() && wanted(submission))
            })
            .collect::<Vec<_>>()
        {
            // One per queued message, which the queue itself bounds.
            let request = self.write_control(json!({
                "subtype":"cancel_async_message", "message_uuid":id, "_cagents_hold":true
            }))?;
            writes.extend(request.writes);
            if let Some(submission) = self.submissions.get_mut(&id) {
                submission.hold = Some(hold);
            }
        }
        Ok(writes)
    }

    /// Keeps a message Claude Code let go of. Beside one that waits for the
    /// reader, it does too.
    pub(super) fn keep_held(
        &mut self,
        input: QueuedInput,
        bytes: usize,
        hold: Hold,
        seen_by_provider: bool,
    ) {
        match hold {
            Hold::ForReader => self.held_state = BufferedState::ForReader,
            Hold::ForUsageLimit => {
                if self.held.is_empty() || self.held_state != BufferedState::ForReader {
                    self.held_state = BufferedState::ForUsageLimit;
                }
            }
            Hold::ForSignIn => {
                if self.held.is_empty()
                    || !matches!(
                        self.held_state,
                        BufferedState::ForReader | BufferedState::ForUsageLimit
                    )
                {
                    self.held_state = BufferedState::ForSignIn;
                }
            }
            Hold::ForRestart => {
                if self.held.is_empty() || self.held_state == BufferedState::ForRestart {
                    self.held_state = BufferedState::ForRestart;
                }
            }
            Hold::Released => {
                if self.held.is_empty() {
                    self.held_state = BufferedState::NextTurn;
                }
            }
        }
        let held = Held {
            input,
            bytes,
            seen_by_provider,
        };
        if held.input.preview.delivery == chat::QueueDelivery::NextStep {
            let position = self
                .held
                .iter()
                .position(|known| known.input.preview.delivery != chat::QueueDelivery::NextStep)
                .unwrap_or(self.held.len());
            self.held.insert(position, held);
        } else {
            self.held.push(held);
        }
    }

    /// The reader asks for a message a Stop is taking out of the queue. It
    /// leaves rather than being held, and the withdrawal already written
    /// answers for them.
    pub(super) fn take_back_from_stop(&mut self, id: &str) -> bool {
        let stopping = self
            .submissions
            .get_mut(id)
            .is_some_and(|submission| submission.hold.take().is_some());
        if stopping {
            for request in self.controls.values_mut() {
                if request["message_uuid"] == id
                    && let Some(request) = request.as_object_mut()
                {
                    request.remove("_cagents_hold");
                }
            }
        }
        stopping
    }

    /// Releases all held messages (`ForReader`, `ForSignIn`, `ForRestart`)
    /// back to `NextTurn`, keeping them buffered locally so they advance once
    /// the current turn finishes without a Stop or blocking failure.
    pub(super) fn release_held(&mut self, step: &mut Step) {
        let held = self.holds_for_reader();
        for submission in self.submissions.values_mut() {
            if submission.hold.is_some() {
                submission.hold = Some(Hold::Released);
            }
        }
        let previous = self.held_state;
        self.held_state = BufferedState::NextTurn;
        if !self.held.is_empty() && previous != BufferedState::NextTurn {
            self.publish_held(step);
        } else {
            self.publish_hold_change(held, step);
        }
    }

    /// Releases reader-held, usage-limit-held, or restart-held messages back
    /// to `NextTurn` while leaving `ForSignIn` held until sign-in recovery is
    /// proven.
    pub(super) fn release_reader_held(&mut self, step: &mut Step) {
        let held = self.holds_for_reader();
        for submission in self.submissions.values_mut() {
            if matches!(
                submission.hold,
                Some(Hold::ForReader | Hold::ForUsageLimit | Hold::ForRestart)
            ) {
                submission.hold = Some(Hold::Released);
            }
        }
        let released_buffered = matches!(
            self.held_state,
            BufferedState::ForReader | BufferedState::ForUsageLimit | BufferedState::ForRestart
        );
        if released_buffered {
            self.held_state = BufferedState::NextTurn;
        }
        if !self.held.is_empty() && released_buffered {
            self.publish_held(step);
        } else {
            self.publish_hold_change(held, step);
        }
    }

    /// Releases sign-in-held messages back to `NextTurn` once sign-in recovery
    /// has been proven, without releasing a `ForReader` or `ForRestart` hold.
    pub(super) fn release_sign_in_held(&mut self, step: &mut Step) {
        let held = self.holds_for_reader();
        for submission in self.submissions.values_mut() {
            if submission.hold == Some(Hold::ForSignIn) {
                submission.hold = Some(Hold::Released);
            }
        }
        let released_buffered = self.held_state == BufferedState::ForSignIn;
        if released_buffered {
            self.held_state = BufferedState::NextTurn;
        }
        if !self.held.is_empty() && released_buffered {
            self.publish_held(step);
        } else {
            self.publish_hold_change(held, step);
        }
    }

    /// Flushes locally buffered messages to Claude Code's stdin queue so
    /// `interrupt { send_now: true }` can deliver them during a running turn.
    fn flush_buffered_to_wire(&mut self, step: &mut Step) {
        for submission in self.submissions.values_mut() {
            if submission.hold.is_some() {
                submission.hold = Some(Hold::Released);
            }
        }
        self.held_state = BufferedState::NextTurn;
        for held in std::mem::take(&mut self.held) {
            let chat::QueuedMessage {
                id,
                text,
                attachments,
                ..
            } = held.input.recovery();
            let reuse_id = (!held.seen_by_provider)
                .then(|| uuid::Uuid::parse_str(&id).ok())
                .flatten();
            match self.write_queued_to_wire(text, attachments, reuse_id) {
                Ok(sent) => {
                    step.writes.extend(sent.writes);
                    step.events.extend(sent.events);
                }
                Err(message) => {
                    self.held.push(held);
                    self.held_state = BufferedState::ForReader;
                    step.events.push(Event::Error {
                        message,
                        fatal: false,
                    });
                }
            }
        }
        self.publish_held(step);
    }

    /// The reader's Send now for locally buffered or reader-held messages:
    /// when idle, pops the first and sends it as `PromptMode::Send` while the
    /// rest remain buffered as `NextTurn`; when busy, flushes buffered
    /// messages to stdin and asks Claude Code to deliver them now.
    pub(super) fn send_held_now(&mut self) -> Result<Step, String> {
        if self.activity.is_busy() {
            if !self.send_now_advertised {
                if self.holds_for_reader() {
                    let mut step = Step::default();
                    self.release_held(&mut step);
                    return Ok(step);
                }
                return Err("This Claude version cannot take queued messages early".into());
            }
            if self.send_now.is_some_and(chat::SendNow::in_flight) && !self.holds_for_reader() {
                return Ok(Step::default());
            }
            let mut step = Step::default();
            self.flush_buffered_to_wire(&mut step);
            let now = self.request_send_now()?;
            step.writes.extend(now.writes);
            step.events.extend(now.events);
            return Ok(step);
        }
        let first = self.held[0].input.recovery();
        let reuse_id = (!self.held[0].seen_by_provider)
            .then(|| uuid::Uuid::parse_str(&first.id).ok())
            .flatten();
        let is_user_prompt = !first.text.trim_start().starts_with('/');
        let mut step = self.submit_prompt(
            first.text,
            first.attachments,
            PromptMode::Send,
            false,
            reuse_id,
        )?;
        self.held.remove(0);
        if is_user_prompt {
            self.turn_is_user_prompt = true;
        }
        for submission in self.submissions.values_mut() {
            if submission.hold.is_some() {
                submission.hold = Some(Hold::Released);
            }
        }
        self.held_state = BufferedState::NextTurn;
        self.publish_held(&mut step);
        Ok(step)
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
        // One left unanswered is replaced: Claude Code finds what it names by
        // ID, so a message the first request sent is not there for the second.
        self.send_now_request = None;
        self.send_now_ask_again = Some(Instant::now() + SEND_NOW_ANSWER_GRACE);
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
    /// Whether Claude Code may still act on a Send now, as it may on one it
    /// was slow to answer.
    pub(super) fn send_now_may_act(&self) -> bool {
        self.send_now
            .map_or(self.send_now_request.is_some(), chat::SendNow::in_flight)
    }

    /// When a Send now Claude Code hasn't answered can be asked for again.
    pub(super) fn send_now_deadline(&self) -> Option<Instant> {
        self.send_now_ask_again
            .filter(|_| self.send_now == Some(chat::SendNow::Requested))
    }

    /// Lets the person ask again once Claude Code has left a Send now
    /// unanswered. The messages stay queued, and a late answer still counts.
    /// A compaction is a wait the person is told of, so the request
    /// stands through one.
    pub(super) fn expire_send_now(&mut self, now: Instant) -> Option<Step> {
        self.send_now_deadline().filter(|at| *at <= now)?;
        if self.activity.is_compacting() {
            self.send_now_ask_again = Some(now + SEND_NOW_ANSWER_GRACE);
            return None;
        }
        let mut step = Step::default();
        self.set_send_now(None, &mut step);
        Some(step)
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
        use crate::notifications::Kind;

        let Some(HandOver { key, outcome }) = self.hand_over.take() else {
            return;
        };
        let execution = self.execution.take().map(|active| active.run);
        if let Some(run) = execution
            && outcome != Kind::Interrupted
        {
            run_execution::publish_settled(run, &mut step.events);
        }
        TurnBoundary::Finished {
            key: Some(key),
            outcome,
        }
        .publish(&mut step.events);
        if let Some(run) = execution {
            run_execution::publish_finished(run, outcome, &mut step.events);
        }
        // A courier message held meanwhile starts the next turn instead.
        self.awaiting_courier = self.courier_held();
        let busy = !self.pending.is_empty() || self.awaiting_courier;
        if !busy && self.reserve_queued_turn(step) {
            return;
        }
        self.status(
            busy,
            if !self.pending.is_empty() {
                "Claude turn ended; decisions remain"
            } else if busy {
                "Claude is starting a message from another session"
            } else if outcome == Kind::Cancelled {
                chat::TURN_INTERRUPTED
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
        self.finish_without_result(id, outcome, reason, "Claude turn complete".into(), step);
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

        let run = self.execution.take().map(|active| active.run);
        if let Some(run) = run {
            run_execution::publish_scope(run, &mut step.events);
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
            run_execution::publish_settled(run, &mut step.events);
        }
        publish_turn_outcome(Some(format!("claude:{id}")), outcome, run, step);
        self.clear_between_turn_interrupts();
        self.advance_attention_generation();
        self.activity.end_turn();
        self.refresh_mode_asked();
        self.turn_carriers = Default::default();
        self.turn_error_items.clear();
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

    /// Notes that Claude Code doesn't have the queued message `id`, though
    /// it has yet to say that it started one the last turn made way for. Its
    /// start can still be on the way, so it has the grace to show, or, once
    /// the next turn is at work, until that ends.
    pub(super) fn lost_in_hand_over(&mut self, id: &str) {
        if self.hand_over.is_none() || !self.queued.iter().any(|queued| queued.id == id) {
            return;
        }
        if let Some(submission) = self.submissions.get_mut(id) {
            submission.missing = true;
            if !self.turn_start.is_started() {
                self.idle_result = None;
                self.arm_idle_result_grace();
            }
        }
    }

    /// Claude Code has been idle, or without a message it was to start, for
    /// the grace. That proves nothing of what it still holds, so it is asked
    /// for all of it back: what it returns never ran and waits for the
    /// reader, and what it doesn't have may have run and is only shown.
    /// Nothing is sent again.
    pub(super) fn expire_hand_over(&mut self) -> Option<Step> {
        use crate::notifications::Kind;

        self.hand_over.as_ref()?;
        let mut step = Step::default();
        let held = self.holds_for_reader();
        let ran = self.turn_start.is_started();
        let stopped = ran && self.end_unreported_turn(&mut step);
        if let Some(hand_over) = &mut self.hand_over
            && hand_over.outcome == Kind::Succeeded
        {
            // The work was cut short, and nothing carried it to an end.
            hand_over.outcome = if stopped {
                Kind::Cancelled
            } else {
                Kind::Interrupted
            };
        }
        let missing = self.show_missing_messages(&mut step);
        if self.queued.is_empty() {
            // What waits behind it does so for the reader, as when Claude Code
            // is asked for its queue back.
            if !self.held.is_empty() {
                self.held_state = BufferedState::ForReader;
            }
            self.clear_between_turn_interrupts();
            self.finish_hand_over(&mut step);
            self.advance_attention_generation();
        } else {
            if ran {
                self.status(true, "Claude is starting the queued messages", &mut step);
            }
            match self.hold_queue() {
                Ok(writes) => step.writes.extend(writes),
                Err(error) => {
                    tracing::warn!(%error, "Cannot ask Claude for its queue back yet");
                    self.arm_idle_result_grace();
                }
            }
        }
        if missing || ran {
            self.settle_send_now(&mut step);
        }
        self.publish_hold_change(held, &mut step);
        Some(step)
    }

    /// Ends the turn that followed one that made way, which Claude Code left
    /// for idle without a result or a word on the messages it was for. Says
    /// whether a Stop ended it.
    fn end_unreported_turn(&mut self, step: &mut Step) -> bool {
        let native_stop = std::mem::take(&mut self.stop_marked);
        let stopped = native_stop || self.interruption == Some(StopProgress::Accepted);
        self.settle_stop_drawn(false, step);
        self.end_stream("", step);
        let carriers = std::mem::take(&mut self.turn_carriers);
        if stopped {
            // As after any Stop, what waits does so for the reader.
            for submission in self.submissions.values_mut() {
                if submission.hold.is_some() {
                    submission.hold = Some(Hold::ForReader);
                }
            }
            if !self.held.is_empty() {
                self.held_state = BufferedState::ForReader;
            }
            let stop = carriers.finish(format!("{}:stopped", uuid::Uuid::new_v4()), None);
            self.settle_stopped_turn(native_stop, &stop, step);
        }
        TurnBoundary::Settled.publish(&mut step.events);
        self.clear_between_turn_interrupts();
        self.advance_attention_generation();
        self.activity.end_turn();
        self.refresh_mode_asked();
        self.ended_interrupted = stopped;
        stopped
    }

    /// Shows each queued message Claude Code lost, once nothing can start it
    /// any more. Says whether there was one.
    pub(super) fn show_missing_messages(&mut self, step: &mut Step) -> bool {
        let missing: Vec<String> = self
            .queued
            .iter()
            .map(|queued| &queued.id)
            .filter(|id| {
                self.submissions
                    .get(*id)
                    .is_some_and(|submission| submission.missing)
            })
            .cloned()
            .collect();
        for id in &missing {
            self.show_missing(id, step);
        }
        if !missing.is_empty() {
            step.events.push(self.queue_listing());
        }
        !missing.is_empty()
    }

    /// Moves a message Claude Code lost from the queue to the conversation,
    /// where it can be read and copied, and says that it may not have gone.
    fn show_missing(&mut self, id: &str, step: &mut Step) {
        self.queued.retain(|queued| queued.id != id);
        if let Some(submission) = self.submissions.get_mut(id) {
            submission.hold = None;
            if let Some(items) = submission.deferred.take() {
                step.events.extend(items.into_iter().map(Event::Item));
            }
        }
        self.shown_missing.push(id.to_owned());
        step.events.push(Event::Item(notice_item(
            chat::may_not_have_gone_id(id),
            MAY_NOT_HAVE_GONE,
            "Claude Code no longer has it waiting and didn't say that it started. Check the conversation before you copy it and send it again.".into(),
        )));
    }

    pub(super) fn confirm_staged_prompt(&mut self, id: &str) {
        if self
            .staged_queue
            .as_ref()
            .is_some_and(|(_, held)| held.input.preview.id == id)
        {
            self.staged_queue = None;
        }
    }

    pub(super) fn retire_turn_submission(&mut self, step: &mut Step) {
        let Some(id) = self.turn_prompt.as_deref() else {
            return;
        };
        let id = id.to_owned();
        self.confirm_staged_prompt(&id);
        self.submissions.remove(&id);
        let previous_len = self.queued.len();
        self.queued.retain(|queued| queued.id != id);
        if self.queued.len() != previous_len {
            step.events.push(self.queue_listing());
        }
    }

    pub(super) fn expire_idle_prompt(&mut self) -> Option<Step> {
        if !self.can_recover_idle_prompt() {
            return None;
        }
        let id = self.turn_prompt.clone()?;
        let native_stop = std::mem::take(&mut self.stop_marked);
        // The recorded stop is the person's Send now taking effect, unless
        // they pressed Stop.
        let made_way = native_stop && self.making_way();
        let stopped =
            !made_way && (native_stop || self.interruption == Some(StopProgress::Accepted));
        let mut step = Step::default();
        self.retire_turn_submission(&mut step);
        self.settle_stop_drawn(made_way, &mut step);
        self.send_now_request = None;
        let handing_over = made_way && !self.queued.is_empty();
        self.set_send_now(handing_over.then_some(chat::SendNow::Stopped), &mut step);
        if self
            .compaction
            .requested()
            .is_some_and(|compact| compact.prompt == id)
        {
            use crate::agent_execution::CompactionOutcome::{Failed, Unconfirmed};
            self.compaction.reset();
            step.compaction = Some(if stopped || made_way {
                Failed("Claude compaction was interrupted".into())
            } else {
                Unconfirmed("Claude went idle without confirming compaction".into())
            });
        }
        self.end_stream("", &mut step);
        if made_way {
            // As after a result that says so: the messages it made way for
            // are still Claude Code's to start, and their turn carries the
            // run on.
            TurnBoundary::Settled.publish(&mut step.events);
            self.hand_over = Some(HandOver::new(format!("claude:{id}")));
            self.advance_attention_generation();
            self.activity.end_turn();
            self.refresh_mode_asked();
            self.turn_carriers = Default::default();
            self.ended_interrupted = false;
            if handing_over {
                self.status(true, "Claude is starting the queued messages", &mut step);
                // Claude Code is idle already, and may not say so again.
                self.arm_idle_result_grace();
            } else {
                self.finish_hand_over(&mut step);
            }
            return Some(step);
        }
        if stopped {
            // Claude Code confirmed the Stop, or recorded it, and is at rest:
            // the turn ended as one whose result says it was stopped.
            let held_before = self.holds_for_reader();
            for submission in self.submissions.values_mut() {
                if submission.hold.is_some() {
                    submission.hold = Some(Hold::ForReader);
                }
            }
            if !self.held.is_empty() {
                self.held_state = BufferedState::ForReader;
            }
            let carriers = std::mem::take(&mut self.turn_carriers);
            let stop = carriers.finish(format!("{id}:stopped"), Some(&id));
            self.settle_stopped_turn(native_stop, &stop, &mut step);
            self.ended_interrupted = true;
            self.finish_without_result(
                &id,
                crate::notifications::Kind::Cancelled,
                None,
                chat::TURN_INTERRUPTED.into(),
                &mut step,
            );
            self.publish_hold_change(held_before, &mut step);
            return Some(step);
        }
        let turn_sign_in_failed = self.turn_sign_in_failed;
        self.finish_without_result(
            &id,
            crate::notifications::Kind::Interrupted,
            Some("Claude went idle without reporting how the message ended.".into()),
            "Claude is idle".into(),
            &mut step,
        );
        if turn_sign_in_failed
            && !self.held.is_empty()
            && !matches!(
                self.held_state,
                BufferedState::ForReader | BufferedState::ForUsageLimit
            )
        {
            self.held_state = BufferedState::ForSignIn;
            self.publish_held(&mut step);
        } else if !self.held.is_empty() && self.held_state == BufferedState::NextTurn {
            self.held_state = BufferedState::ForReader;
            self.publish_held(&mut step);
        }
        Some(step)
    }

    /// Whether a main-turn result is how the turn made way for the person's
    /// Send now rather than an ending of its own: Claude Code stopped it, or
    /// cut it short to start the messages as a new turn. A Stop the person
    /// pressed meanwhile makes it their stop, and a failure with its own
    /// account of itself is still that failure. A request Claude Code was slow
    /// to answer may have cut the turn short all the same.
    pub(super) fn result_made_way(&self, frame: &Value) -> bool {
        self.making_way() && cut_short(frame)
    }

    /// Whether a stop of the turn now is its making way for the person's
    /// Send now rather than a Stop they pressed.
    pub(super) fn making_way(&self) -> bool {
        self.send_now_request.is_some()
            && self.send_now.is_none_or(chat::SendNow::in_flight)
            && self.interruption.is_none()
    }

    /// Has the marker of the turn that just ended say what stopped it. A Stop
    /// pressed after the record was drawn makes it a stop, and one
    /// Claude Code refused does not. Without one, a reply cut short for a
    /// Send now stays that, though its messages started or were taken back
    /// first, or the turn failed. The transcript keeps only the record, so
    /// that is noted beside it.
    pub(super) fn settle_stop_drawn(&mut self, made_way: bool, step: &mut Step) {
        let Some((mut marker, record)) = self.stop_drawn.take() else {
            return;
        };
        let drawn_cut_short = matches!(
            &marker.content,
            ItemContent::Delivery { summary, .. } if summary == chat::CUT_SHORT_NOTICE
        );
        let cut_short = made_way || (drawn_cut_short && self.interruption.is_none());
        // Who pressed the Stop is the runtime's to say, which saw it asked.
        let notice = if cut_short {
            chat::CUT_SHORT_NOTICE
        } else {
            chat::STOPPED_UNATTRIBUTED_NOTICE
        };
        if chat::explain_stop(&mut marker, notice) {
            step.events.push(Event::Item(marker));
        }
        if cut_short {
            let receipt = StopReceipt {
                id: record,
                anchors: Vec::new(),
                made_way: true,
            };
            self.save_stop(self.session_id.as_deref(), &receipt);
        }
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
        if released {
            self.settle_awaiting_courier(step);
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
        let refused_turn =
            (!reset && self.turn_start.is_confirmed()).then_some(self.attention_generation);
        let rejection = if reset {
            Rejection::Unacknowledged(
                "Claude Code reset the conversation holding the message".into(),
            )
        } else {
            Rejection::Refused(format!("Claude Code {state} the message"))
        };
        self.courier.reject(rejection, refused_turn);
        self.settle_awaiting_courier(step);
    }
    /// Whether Claude Code holds a message the courier steered in, which
    /// starts the next turn if the one it was meant for has ended.
    pub(super) fn courier_held(&self) -> bool {
        self.courier.is_in_flight()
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
            if !self.ended_interrupted && self.reserve_queued_turn(step) {
                return;
            }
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
            self.courier.reject(
                crate::chat::runtime::Rejection::Unacknowledged(
                    "Claude Code took the message into the turn that was stopped".into(),
                ),
                None,
            );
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
        self.queued_turn_reserved = false;
        self.idle_result = None;
        self.ended_interrupted = false;
        if self.between_turn_stop_generation.take() == Some(self.attention_generation) {
            // A between-turn Stop may still answer for a courier
            // message, but it cannot settle this turn.
            self.clear_between_turn_interrupts();
        }
        if self.turn_start.begin() {
            // A stop's marker still held for an answer that never came
            // belongs to the turn before.
            self.publish_held_stop_notice(step, false);
            self.turn_error_items.clear();
            self.suggestion_turn = None;
            step.events.push(Event::PromptSuggestionCleared);
            self.stop_marked = false;
            self.stop_drawn = None;
            TurnBoundary::Started.publish(&mut step.events);
        }
    }
    pub(super) fn confirm_turn_start(&mut self, step: &mut Step) {
        self.queued_turn_reserved = false;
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
        self.turn_prompt_queued = false;
        self.turn_is_user_prompt = false;
        self.turn_sign_in_failed = false;
        self.autonomous_turn = false;
        self.idle_result = None;
        self.moved_commands.clear();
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
            self.trying_again = None;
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
    /// One pressed between turns has none to stop.
    pub(super) fn stopping(&self) -> bool {
        self.activity.is_busy()
            && self.between_turn_stop_generation != Some(self.attention_generation)
            && match self.interruption {
                Some(StopProgress::Accepted) => true,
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
    /// a queued message's progress, waits beneath them. A request that is made
    /// again holds up either work.
    pub(super) fn turn_status(&self) -> Event {
        let restart = self.restart_wait();
        let detail = if self.stopping() {
            chat::TURN_STOPPING
        } else if let Some(again) = &self.trying_again {
            again
        } else if self.activity.is_compacting() {
            COMPACTING
        } else if self.compaction_failed {
            COMPACTION_FAILED
        } else if let Some(restart) = restart
            .as_deref()
            .filter(|_| self.reported.is_empty() || self.reported == WORKING)
        {
            restart
        } else if self.reported.is_empty() {
            // Nothing was reported yet: the turn is at work.
            WORKING
        } else {
            &self.reported
        };
        self.activity.status(detail)
    }
    /// Claude Code's request failed and it makes it again by itself, which it
    /// does for minutes when the network is gone. A first time that is soon
    /// over says nothing. One of a subagent mostly comes as its tool's
    /// progress instead.
    pub(super) fn try_again(&mut self, frame: &Value, step: &mut Step) {
        if frame["parent_tool_use_id"]
            .as_str()
            .is_some_and(|parent| !parent.is_empty())
            || !self.activity.is_busy()
        {
            return;
        }
        let (Some(attempt), Some(most)) =
            (frame["attempt"].as_u64(), frame["max_retries"].as_u64())
        else {
            return;
        };
        // Such as a wait for a usage limit, or for an answer that never began.
        let long = most == 1 || frame["retry_delay_ms"].as_u64() >= Some(5_000);
        if attempt < 2 && !long {
            return;
        }
        let why = match frame["error_status"].as_u64() {
            // It got no answer at all.
            None => "Can't reach Claude",
            Some(429) => "Claude is limiting requests",
            Some(529) => "Claude is overloaded",
            Some(500..) => "Claude's service has a problem",
            Some(_) => "Claude's request failed",
        };
        self.trying_again = Some(chat::trying_again(why, attempt, most));
        step.events.push(self.turn_status());
    }
    /// The model answers, so Claude Code no longer tries again.
    pub(super) fn answered(&mut self, step: &mut Step) {
        if self.trying_again.take().is_some() {
            step.events.push(self.turn_status());
        }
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
            if let Some(id) = frame["command_uuid"]
                .as_str()
                .filter(|id| self.is_turn_prompt(Some(id)))
            {
                self.turn_prompt_received = true;
                self.turn_prompt_queued = false;
                self.autonomous_turn = false;
                self.confirm_staged_prompt(id);
            }
            self.idle_result = None;
        }
        match frame["status"].as_str() {
            Some("compacting") => {
                let written = frame["compact_output_chars"].as_u64();
                if self.activity.is_compacting() {
                    // Claude Code repeats it while the compaction runs. Only
                    // more of the summary shows that Claude answers.
                    if written > self.compacted {
                        self.compacted = written;
                        self.answered(step);
                    }
                    return;
                }
                self.compacted = written;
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
        self.trying_again = None;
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
            // When unblocked, reserve the next buffered turn so the actor runs
            // `stage_queued_turn()` (and account scope revalidation) after this step.
            if self.awaiting_courier || self.ended_interrupted || !self.reserve_queued_turn(step) {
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
        }
        self.retired.push_back(id);
        if self.retired.len() > 512 {
            self.retired.pop_front();
        }
    }
    pub(super) fn interrupt(&mut self, by: StopBy) -> Result<Step, String> {
        let held = self.holds_for_reader();
        let mut step = self.request_interrupt(by)?;
        self.publish_hold_change(held, &mut step);
        Ok(step)
    }
    fn request_interrupt(&mut self, by: StopBy) -> Result<Step, String> {
        let generation = self.attention_generation;
        // Either of two attempts can confirm Stop. Further presses
        // leave room for other controls if Claude never answers.
        if self.interruption == Some(StopProgress::Accepted)
            || self
                .controls
                .values()
                .filter(|request| interrupt_generation(request) == Some(generation))
                .nth(1)
                .is_some()
        {
            // What was queued since the last Stop still waits.
            let mut writes = if by.holds_queue() {
                self.hold_queue()?
            } else {
                Vec::new()
            };
            if by == (StopBy::Owner { subagents: true }) {
                writes.extend(self.stop_spared_agents(generation)?);
            }
            return Ok(Step {
                writes,
                ..Step::default()
            });
        }
        let mut request = json!({"subtype":"interrupt", "_cagents_turn": generation});
        if self.spares_background && by != (StopBy::Owner { subagents: true }) {
            request["spare_background_tasks"] = json!(true);
        }
        // Only a question a background agent asked keeps the conversation
        // busy: no turn runs, and none is about to. A message a stopped turn
        // took in, or one being withdrawn for the reader, starts none.
        let only_a_question = !self.pending.is_empty()
            && !self.turn_start.needs_result()
            && self.hand_over.is_none()
            && self.submissions.values().all(|submission| {
                submission.released
                    || submission.hold.is_some_and(Hold::is_held_for_reader)
                    || submission.missing
            });
        // Claude may have stopped answering, which is when a Stop matters
        // most. Each turn has at most two.
        let mut step = self.write_control(request)?;
        let stop = string(&step.writes[0], "request_id").to_owned();
        // Without the flag too, an interrupt ends agents but no commands.
        step.writes.extend(self.stop_moved_commands());
        if by.holds_queue() {
            let withdrawn = self.hold_queue()?;
            step.writes.splice(0..0, withdrawn);
        }
        let in_courier_gap = self.awaiting_courier && !self.turn_start.is_started();
        if in_courier_gap || !self.activity.is_busy() || only_a_question {
            self.between_turn_stop_generation = Some(generation);
        }
        let held_message = self
            .submissions
            .iter()
            .find(|(_, submission)| submission.courier && !submission.released)
            .map(|(id, _)| id.clone());
        self.stop_requests.push_back(StopRequest {
            request_id: stop,
            generation,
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

    /// Stops the background agents that an earlier Stop of `generation`
    /// left running, each by its own task, as another interrupt has no turn
    /// left to end.
    fn stop_spared_agents(&mut self, generation: u64) -> Result<Vec<Value>, String> {
        let takes_agents = |request: &Value| {
            interrupt_generation(request) == Some(generation)
                && request["spare_background_tasks"] != true
        };
        if !self.spares_background || self.controls.values().any(takes_agents) {
            return Ok(Vec::new());
        }
        let mut tasks =
            self.background_agents
                .iter()
                .filter(|tool| self.ended_agent(tool).is_none())
                .filter_map(|tool| self.agent_task(tool))
                .filter(|task| {
                    !self.controls.values().any(|request| {
                        request["subtype"] == "stop_task" && request["task_id"] == *task
                    })
                })
                .map(str::to_owned)
                .collect::<Vec<_>>();
        tasks.sort_unstable();
        let mut writes = Vec::new();
        for task in tasks {
            // One for each agent at most, so the limit on requests in hand
            // does not leave some of them running.
            let stop = self.write_control(json!({"subtype":"stop_task", "task_id":task}))?;
            writes.extend(stop.writes);
        }
        Ok(writes)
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
    /// Ends the calls of the parent turn a Stop ended, and marks the stop in
    /// the conversation where Claude Code's own record, `native`, didn't.
    pub(super) fn settle_stopped_turn(
        &mut self,
        native: bool,
        stop: &StopReceipt,
        step: &mut Step,
    ) {
        self.settle_stopped_calls(None, step);
        if native {
            let generation = self.attention_generation;
            self.controls
                .retain(|_, request| interrupt_generation(request) != Some(generation));
        } else {
            self.save_stop(self.session_id.as_deref(), stop);
            step.events
                .push(Event::Item(chat::stopped_notice(stop.id.clone())));
        }
    }

    pub(super) fn save_stop(&self, session: Option<&str>, stop: &StopReceipt) {
        if let (Some(root), Some(session)) = (&self.saved_root, session)
            && let Err(error) = stop_markers::save(root, session, stop, self.saved_source.as_ref())
        {
            tracing::warn!(%error, "Cannot save Claude stop marker");
        }
    }

    pub(super) fn interrupt_accepted(&mut self, generation: u64, step: &mut Step) {
        if let Some(ended) = self.deferred_attention.remove(&generation) {
            self.finish_deferred(generation, ended, true, step);
        } else if generation == self.attention_generation && self.interruption.is_some() {
            self.interruption = Some(StopProgress::Accepted);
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
                    run_execution::publish_scope(run, &mut step.events);
                }
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
            if latest && !self.activity.is_busy() {
                self.reserve_queued_turn(step);
            }
            ended.outcome
        };
        publish_turn_outcome(ended.key, outcome, ended.execution, step);
    }
}
