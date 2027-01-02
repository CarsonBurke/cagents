use super::*;

const READ_ONLY: &str = "This saved conversation is read-only; no provider was started";

impl Adapter for Claude {
    fn provider(&self) -> Option<crate::agent::Provider> {
        Some(crate::agent::Provider::Claude)
    }

    fn provider_metadata(&self) -> super::super::ProviderMetadata {
        super::super::ProviderMetadata::Claude {
            prepared_identity: self
                .prepared_identity
                .clone()
                .map(|identity| PreparedIdentity {
                    limits: self.limits.clone(),
                    named: self.naming.named,
                    ..identity
                }),
        }
    }

    fn delegation_restrictions(
        &self,
        process: &ProcessSpec,
    ) -> Vec<crate::agent_execution::permission::Restriction> {
        if self.history_only {
            return Vec::new();
        }
        crate::agent_execution::permission::Ceiling::conversation_launch_sandbox(
            Provider::Claude,
            &spawned_launch(process),
        )
        .into_iter()
        .collect()
    }

    fn restrict(&mut self, limits: &serde_json::Map<String, Value>) {
        if let Some(prepared) = &self.prepared_identity {
            self.restore_settings = prepared.settings.restricted(limits).controls();
        }
        self.limits.clone_from(limits);
    }

    fn already_named(&mut self) {
        self.naming.named = true;
    }

    fn approval_line(&self, request: &Request) -> Option<chat::ApprovalLine> {
        if request.kind != chat::RequestKind::Approval {
            return None;
        }
        let asked = &self.pending.get(&request.id)?["request"];
        if string(asked, "subtype") != "can_use_tool" {
            return None;
        }
        let mut line = approval_line(string(asked, "tool_name"), &asked["input"])?;
        line.whole &= unnamed_path(asked).is_none() && self.shell_place.unsaid(asked).is_none();
        Some(line)
    }

    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        run_execution::admit_run(
            "Claude",
            &command,
            self.execution.is_active() || self.activity.is_busy(),
            false,
        )?;
        let Command::Prompt {
            text, attachments, ..
        } = command
        else {
            unreachable!("only a prompt is correlated");
        };
        if self.history_only {
            return Err(READ_ONLY.into());
        }
        // The run is not the reader's word: what a Stop left stays held.
        let mut step = self.send_prompt(text, attachments, PromptMode::Send)?;
        let key = step
            .writes
            .iter()
            .find_map(|frame| {
                (frame["type"] == "user")
                    .then(|| frame["uuid"].as_str())
                    .flatten()
            })
            .ok_or("Claude did not assign an identity to the prompt")?
            .to_owned();
        self.execution.start(run, ());
        run_execution::publish_started(run, format!("claude:{key}"), &mut step.events);
        Ok(step)
    }
    fn stop_task(&mut self, item: &str) -> Result<Step, String> {
        let task = self
            .level_tasks
            .iter()
            .map(|(id, _)| id)
            .find(|id| self.level_task_call(id) == Some(item))
            .cloned()
            .ok_or(chat::TASK_NOT_RUNNING)?;
        let mut step =
            self.control(json!({"subtype":"stop_task", "task_id":task, "_cagents_task":true}))?;
        step.prompt_acknowledgement = step.writes[0]["request_id"]
            .as_str()
            .map(|request| PromptAcknowledgement::Pending(request.into()));
        Ok(step)
    }
    fn initialization_pending(&self) -> bool {
        !self.history_only && !self.ready
    }
    fn stopped_continuity(&self) -> super::super::StoppedContinuity {
        // A failed restart may have confirmed its session on another frame.
        // Keep the last complete overlay for a retry if only part was applied,
        // with the mode the person chose since, if Claude took one.
        let prepared = self
            .prepared_identity
            .as_ref()
            .map(|prepared| &prepared.settings);
        let settings = if self.ready {
            self.settings
                .without(&self.limits, prepared, &self.added_rules)
        } else {
            let Some(prepared) = prepared else {
                return super::super::StoppedContinuity::None;
            };
            let mut settings = prepared.clone();
            if let Some(mode) = &self.settings.permission_mode {
                settings.permission_mode = Some(mode.clone());
            }
            settings
        };
        if settings.is_empty() {
            super::super::StoppedContinuity::None
        } else {
            super::super::StoppedContinuity::Claude(settings)
        }
    }
    fn outcome_pending(&self) -> bool {
        !self.deferred_attention.is_empty()
    }
    fn control_pending(&self) -> bool {
        // A title only adds to what the chat shows.
        !self.controls.values().all(naming::is_title_request)
    }
    fn mode_pending(&self) -> bool {
        self.bypass_awaited
            || self
                .controls
                .values()
                .any(|request| request["subtype"] == "set_permission_mode")
    }
    fn mode_wait(&self) -> Option<String> {
        (!self.activity.is_busy() && self.restart_holders() > 0)
            .then(|| self.restart_wait())
            .flatten()
            .map(|wait| format!("{wait}. Ask Claude to stop that work or choose another mode"))
    }
    fn take_restart(&mut self) -> Option<Result<super::super::ProviderRestart, String>> {
        if !self.bypass_awaited || !self.ready_to_restart(Instant::now()) {
            return None;
        }
        self.bypass_awaited = false;
        let restarted = self.restarted();
        if restarted.is_err() && self.held_state == BufferedState::ForRestart {
            // Nothing takes them on, so they wait for the reader.
            self.held_state = BufferedState::ForReader;
        }
        Some(restarted)
    }
    fn outcome_deadline(&self) -> Option<Instant> {
        self.deferred_attention
            .values()
            .map(|ended| ended.deadline)
            .chain(self.idle_result_deadline())
            .chain(self.stranded_deadline())
            .chain(self.send_now_deadline())
            .chain(self.command_move_deadline())
            .chain(self.restart_deadline())
            .min()
    }
    fn expire_outcome(&mut self, now: Instant) -> Option<Step> {
        if let Some(step) = self.expire_stranded_agent(now) {
            return Some(step);
        }
        if let Some(step) = self.expire_send_now(now) {
            return Some(step);
        }
        if let Some(step) = self.move_awaited_command(now) {
            return Some(step);
        }
        if self.bypass_awaited && self.change_given_up_at().is_some_and(|at| at <= now) {
            let mut step = Step::default();
            self.retire_permission_requests(&mut step);
            return Some(step);
        }
        if self.background_reported.is_some_and(|at| at <= now) {
            // The restart goes ahead from here.
            self.background_reported = None;
        }
        if self.idle_result_deadline().is_some_and(|at| at <= now) {
            self.idle_result = None;
            if let Some(step) = self
                .expire_idle_prompt()
                .or_else(|| self.expire_hand_over())
            {
                return Some(step);
            }
        }
        let (&generation, _) = self
            .deferred_attention
            .iter()
            .filter(|(_, ended)| ended.deadline <= now)
            .min_by_key(|(_, ended)| ended.deadline)?;
        let mut ended = self.deferred_attention.remove(&generation)?;
        // A reply can still settle its original peer, while the expired
        // outcome is final once its controls are retired.
        self.controls
            .retain(|_, request| interrupt_generation(request) != Some(generation));
        // A named abort can arrive in a success envelope. The turn ended
        // early, but only the matching reply can attribute that to Stop, and
        // the reader asked for one, so it is no failure to try again either.
        ended.outcome = crate::notifications::Kind::Interrupted;
        let reason = "Claude ended the turn before confirming Stop";
        ended.abort_diagnostic = Some(match ended.abort_diagnostic.take() {
            Some(detail) => format!("{reason}. {detail}"),
            None => reason.into(),
        });
        let mut step = Step::default();
        self.finish_deferred(generation, ended, false, &mut step);
        Some(step)
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        if !self.async_input {
            return None;
        }
        let admitted = |message: &chat::QueuedMessage| {
            self.submissions
                .get(&message.id)
                .filter(|submission| {
                    submission.missing || (submission.admitted && submission.deferred.is_some())
                })
                .map(|submission| &submission.input)
        };
        // One Claude Code lost may have run. The reader decides on it, as on
        // any message an ended chat gives back; nothing sends it again.
        let staged = self
            .shown_missing
            .iter()
            .filter_map(|id| self.submissions.get(id))
            .map(|submission| &submission.input)
            .chain(self.staged_queue.as_ref().map(|(_, held)| &held.input));
        let proved: Vec<_> =
            if self.held_state.is_held_for_reader() {
                staged
                    .chain(
                        self.held.iter().map(|held| &held.input).filter(|input| {
                            input.preview.delivery == chat::QueueDelivery::NextStep
                        }),
                    )
                    .chain(
                        self.queued.iter().filter_map(admitted).filter(|input| {
                            input.preview.delivery == chat::QueueDelivery::NextStep
                        }),
                    )
                    .chain(
                        self.queued.iter().filter_map(admitted).filter(|input| {
                            input.preview.delivery != chat::QueueDelivery::NextStep
                        }),
                    )
                    .chain(
                        self.held.iter().map(|held| &held.input).filter(|input| {
                            input.preview.delivery != chat::QueueDelivery::NextStep
                        }),
                    )
                    .map(QueuedInput::recovery)
                    .collect()
            } else {
                staged
                    .chain(self.queued.iter().filter_map(admitted))
                    .chain(self.held.iter().map(|held| &held.input))
                    .map(QueuedInput::recovery)
                    .collect()
            };
        // Optimistically shown wire submissions have not been reported held by
        // the provider. Locally buffered and staged messages were never
        // written and are always proved. The courier's are its own to deliver,
        // never the person's.
        (!proved.is_empty()
            || (self.queued.is_empty()
                && self
                    .submissions
                    .values()
                    .all(|submission| submission.courier || submission.missing)))
        .then_some(proved)
    }
    fn limit_held_queue(&self) -> bool {
        !self.held.is_empty()
            && self.held_state == BufferedState::ForUsageLimit
            && self.queued.is_empty()
            // A move sends everything it carries, and one that may have run
            // is only the reader's to send again.
            && self.shown_missing.is_empty()
            && !self
                .submissions
                .values()
                .any(|submission| submission.hold == Some(Hold::ForReader))
    }
    fn queued_turn_pending(&self) -> bool {
        self.queued_turn_reserved
    }
    fn defer_queued_turn(&mut self) {
        if std::mem::take(&mut self.queued_turn_reserved) {
            self.activity.set_reserved(false);
        }
    }
    fn login_recovered(&mut self) {
        if self.held_state != BufferedState::ForSignIn
            || self.activity.is_busy()
            || self.turn_start.is_started()
        {
            return;
        }
        self.held_state = BufferedState::NextTurn;
        if self.can_auto_advance_buffered() {
            for submission in self.submissions.values_mut() {
                if submission.hold == Some(Hold::ForSignIn) {
                    submission.hold = Some(Hold::Released);
                }
            }
            self.queued_turn_reserved = true;
            self.activity.set_reserved(true);
            self.capabilities_dirty = true;
        } else {
            self.held_state = BufferedState::ForSignIn;
        }
    }
    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        if !std::mem::take(&mut self.queued_turn_reserved) {
            return Err("Claude has no queued turn to prepare".into());
        }
        self.activity.set_reserved(false);
        let mut step = Step::default();
        if self.turn_start.is_started() || self.activity.is_busy() {
            let held = self.holds_for_reader();
            self.publish_hold_change(held, &mut step);
            return Ok(step);
        }
        if self.has_next_turn_buffered() {
            self.start_next_buffered(&mut step);
        } else {
            let held = self.holds_for_reader();
            self.publish_hold_change(held, &mut step);
            self.status(false, "Claude turn complete", &mut step);
        }
        Ok(step)
    }
    fn queued_turn_written(&mut self, request: u64) {
        if self
            .staged_queue
            .as_ref()
            .is_some_and(|(seq, _)| *seq == request)
        {
            self.staged_queue = None;
        }
    }
    fn refresh_visible_context(&mut self, observed: &dyn Fn() -> bool) -> Option<Step> {
        if !self.ready
            || self.activity.is_busy()
            || !self.context_usage_stale
            || self
                .controls
                .values()
                .any(|request| request["subtype"] == "get_context_usage")
            || !observed()
        {
            return None;
        }
        // Summary avoids per-category token-counting calls on CLI versions
        // that support it. Older CLIs only see this request when shown; retries
        // omit `detail` so a CLI that rejects it is not probed repeatedly.
        let mut request = json!({
            "subtype": "get_context_usage",
            "_cagents_automatic": true,
        });
        if self.context_usage_retries == 0 {
            request["detail"] = json!("summary");
        }
        let step = self.control(request).ok()?;
        self.context_usage_stale = false;
        self.context_usage_retry_at = None;
        Some(step)
    }

    fn metadata_wake(&self) -> Option<super::super::MetadataWake> {
        // A stop held for Claude Code's answer shows within a moment, should
        // the answer be slow to come.
        if let Some(held) = &self.held_stop_notice
            && !held.shown
        {
            return Some(super::super::MetadataWake::retry(
                held.since + HELD_STOP_NOTICE_WAIT,
            ));
        }
        // Result frames account for ordinary writes during a turn. While
        // idle a title can change without any provider frame to wake us.
        if self.activity.is_busy() {
            return None;
        }
        // The title can wait for the page someone asked for.
        if let Some(rest) = self.history_rest.wake() {
            return Some(rest);
        }
        let title = self
            .titles
            .as_ref()
            .and_then(|titles| titles.metadata_wake());
        let tail = self
            .history
            .as_ref()
            .filter(|history| {
                self.session_id
                    .as_ref()
                    .is_none_or(|id| id == &history.session_id)
            })
            .and_then(|history| history.tail.as_ref()?.retry_at)
            .map(super::super::MetadataWake::retry);
        let context = self
            .ready
            .then_some(self.context_usage_retry_at)
            .flatten()
            .map(super::super::MetadataWake::retry);
        title
            .into_iter()
            .chain(tail)
            .chain(context)
            .reduce(|a, b| a.with(b))
    }
    fn set_visible(&mut self, visible: bool) {
        if let Some(titles) = &mut self.titles {
            titles.set_visible(visible);
        }
        if visible
            && let Some(tail) = self
                .history
                .as_mut()
                .and_then(|history| history.tail.as_mut())
        {
            tail.retry_at = Some(Instant::now());
        }
    }
    fn refresh_metadata(&mut self) -> Option<Step> {
        if self
            .held_stop_notice
            .as_ref()
            .is_some_and(|held| !held.shown && held.since.elapsed() >= HELD_STOP_NOTICE_WAIT)
        {
            let mut step = Step::default();
            self.show_held_stop_notice(&mut step);
            return Some(step);
        }
        if self.activity.is_busy() {
            return None;
        }
        if self.ready
            && self
                .context_usage_retry_at
                .is_some_and(|at| at <= Instant::now())
        {
            self.context_usage_retry_at = None;
            if self.usage.context_budget() == 0 {
                self.context_usage_stale = true;
            }
        }
        if self.history_rest.wake().is_some() {
            return self.earlier_page_read();
        }
        let title = self.session_id.as_ref().and_then(|id| {
            self.titles
                .as_mut()?
                .refresh(id)
                .map(|title| (id.clone(), title))
        });
        let mut step = self.refresh_history_tail();
        if let Some((id, title)) = title {
            step.events.push(Event::Session {
                id,
                title: Some(title),
            });
        }
        (!step.events.is_empty() || step.history_append.is_some()).then_some(step)
    }

    fn initialize(&mut self) -> Result<Step, String> {
        self.initialize_for_start()
            .map_err(|error| error.to_string())
    }
    fn initialize_for_start(&mut self) -> Result<Step, super::super::SetupError> {
        let mut step = if self.history_only {
            Step::default()
        } else {
            self.handshake()
                .map_err(super::super::SetupError::Invalid)?
        };
        step.events
            .extend(self.history_missing.take().map(Event::Item));
        if let Some(mut history) = self.history.take() {
            history.settle_stopped();
            self.refused_agents = history.refused_launches();
            // A message marked where it was is explained there.
            if let Some(body) = unplaced_records(
                history.unplaced,
                history.chain.iter().all(|link| link.offset().is_some()),
                !self.history_only,
            ) {
                step.events.push(Event::Item(history_notice(
                    "Some saved messages are not shown",
                    body,
                )));
            }
            self.history_outcomes = std::mem::take(&mut history.call_outcomes);
            self.history_blocked_calls = std::mem::take(&mut history.blocked_calls);
            self.background_agents.extend(
                history
                    .background_agent_tools
                    .iter()
                    .filter(|id| history.agent_status.get(*id) == Some(&ToolStatus::Running))
                    .cloned(),
            );
            let from = history.offset;
            let frames = history.page_for_start()?;
            let last_turn = history.last_turn_since(history.offset);
            let (prior_tasks, mut plan) = history.seed_plan_before(history.offset)?;
            self.plan_tasks = prior_tasks;
            let (mut history_step, turn_events) = self
                .replay_history_from(&frames, last_turn.unwrap_or(0))
                .map_err(super::super::SetupError::Invalid)?;
            // The tasks are kept for the calls that follow whether or not
            // the plan they make is pinned.
            let (before, turn) = history_step.events.split_at(turn_events);
            let published = |event: &Event| match event {
                Event::Plan { steps } => Some(steps.clone()),
                _ => None,
            };
            before
                .iter()
                .filter_map(published)
                .for_each(|steps| plan.publish(steps));
            if last_turn.is_some() {
                plan.turn_started();
            }
            turn.iter()
                .filter_map(published)
                .for_each(|steps| plan.publish(steps));
            self.login.resumed();
            let plan = plan.pinned();
            let mut calls = history.agent_addresses.iter().collect::<Vec<_>>();
            calls.sort_by_key(|(tool, _)| history.agent_tools.get(*tool));
            for (tool, agent) in calls {
                self.agent_call(agent, tool);
            }
            // Replayed Agent tool uses can reinsert completed background jobs.
            // The full history index is authoritative even when a sidecar is
            // absent or fell outside the bounded child-history window.
            self.background_agents
                .retain(|id| history.agent_status.get(id) == Some(&ToolStatus::Running));
            self.waiting_agents.clear();
            // Every launch the full history recorded, including those before
            // the page shown, so a later message to one still names it.
            let mut addresses = history.agent_addresses.iter().collect::<Vec<_>>();
            addresses.sort_by_key(|(tool, _)| history.agent_tools.get(*tool));
            for (tool, agent) in addresses {
                if self.addressed_agents.insert(tool.clone()) {
                    history_step.events.push(Event::AgentAddress(AgentAddress {
                        address: agent.clone(),
                        subagent: tool.clone(),
                    }));
                }
            }
            let mut children = history.subagent_frames().unwrap_or_default();
            // An agent's own background commands are settled by the
            // notifications its sidecar recorded, which follow their launches.
            for (tool, outcome) in children
                .iter_mut()
                .flat_map(|(.., outcomes)| std::mem::take(outcomes))
            {
                if !history.agent_tools.contains_key(&tool) {
                    self.history_outcomes.insert(tool, outcome);
                }
            }
            for (parent, kind, description, frames, _) in children {
                history_step.events.push(Event::Subagent {
                    model: None,
                    waiting: None,
                    detail: None,
                    background: None,
                    id: parent.clone(),
                    kind,
                    description,
                    status: history.agent_status.get(&parent).copied(),
                });
                // Shares what the page it opens beside may read.
                for frame in frames.iter().rev() {
                    self.read_saved_outputs(frame);
                }
                for mut frame in frames {
                    frame["parent_tool_use_id"] = json!(parent);
                    self.observe_nested(&frame);
                    let mut child_step = Step::default();
                    if self
                        .message_with_tools(&frame, &mut child_step, true)
                        .is_ok()
                    {
                        history_step.events.extend(child_step.events);
                    }
                }
            }
            let failure_details = history_step
                .events
                .iter()
                .filter_map(|event| {
                    if let Event::Subagent {
                        id,
                        status: Some(ToolStatus::Failed),
                        detail: Some(detail),
                        ..
                    } = event
                    {
                        Some((id.clone(), detail.clone()))
                    } else {
                        None
                    }
                })
                .collect::<HashMap<_, _>>();
            // Agents the page shown already named keep its full words.
            let named = history_step
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::Subagent { id, kind, .. } if !kind.is_empty() => Some(id.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let mut statuses = history.agent_status.iter().collect::<Vec<_>>();
            statuses.sort_by_key(|(id, _)| history.agent_tools.get(*id));
            for (id, status) in statuses {
                if self.refused_agents.contains(id) {
                    continue;
                }
                // Its name and task as the call gave them, for an agent the
                // page shown does not reach back to: the sidecars read may
                // not reach to it either.
                let label = history
                    .agent_labels
                    .get(id)
                    .filter(|_| !named.contains(id))
                    .cloned()
                    .unwrap_or_default();
                if let Some(full_label) = history.agent_labels.get(id) {
                    self.record_agent_profile(id, full_label.clone(), None);
                }
                let status = if self.is_superseded(id) {
                    &ToolStatus::Ended
                } else {
                    status
                };
                if !self.agent_tool(id) {
                    self.represented_agents.set(id, *status);
                }
                if *status == ToolStatus::Stopped {
                    self.ended_agents.push_back((id.clone(), *status));
                } else if *status == ToolStatus::Ended {
                    self.unconfirmed_agents.insert(id.clone());
                } else if *status == ToolStatus::Failed {
                    self.recent_failed_agents.push_back(id.clone());
                }
                history_step.events.push(Event::Subagent {
                    model: None,
                    waiting: None,
                    detail: if *status == ToolStatus::Ended {
                        Some(
                            "Earlier run ended; see its transcript for the recorded outcome".into(),
                        )
                    } else if *status == ToolStatus::Failed {
                        failure_details.get(id).cloned()
                    } else {
                        None
                    },
                    id: id.clone(),
                    kind: label.kind,
                    description: label.description,
                    status: Some(*status),
                    // Replayed launches say whether an agent ran in the
                    // background, but this process never started it, so its
                    // interrupt cannot stop it either.
                    background: Some(false),
                });
            }
            let (rows, mut children): (Vec<_>, Vec<_>) =
                history_step.events.into_iter().partition(|event| {
                    matches!(
                        event,
                        Event::Item(_) | Event::ToolSettlement { parent: None, .. }
                    )
                });
            children.retain(|event| match event {
                Event::Subagent { id, .. } => !self.refused_agents.contains(id),
                Event::AgentAddress(_)
                | Event::SubagentItem { .. }
                | Event::SubagentHistory { .. }
                | Event::SubagentTextDelta { .. }
                | Event::SubagentItemsRemoved { .. }
                | Event::ToolSettlement {
                    parent: Some(_), ..
                } => true,
                _ => false,
            });
            let mut items = settled(rows);
            self.stop_earlier_steps(&mut items);
            if let Some(tail) = &mut history.tail {
                tail.after = items.last().map(|item| item.id.clone());
                if tail.shown {
                    items.push(tail.item());
                }
            }
            step.events.push(Event::History {
                unfetched: Some(history.unfetched(from - history.offset, items.len())),
                items,
                has_earlier: history.offset > 0,
            });
            step.events.extend(self.earlier_children(children));
            // The indexed end can lack tasks the plan began with.
            step.events.extend(
                plan.filter(|_| history.ending.is_none())
                    .map(|steps| Event::Plan { steps }),
            );
            self.history = Some(history);
        }
        if self.history_only {
            self.observe_title(&mut step);
            let reason = if self.forced_history {
                chat::ReadOnlyReason::NOT_STARTED.into()
            } else {
                chat::ReadOnlyReason::FolderMissing(self.cwd.clone())
            };
            step.events.push(Event::ReadOnlyHistory {
                reason: reason.clone(),
            });
            step.events.push(Event::Status {
                busy: false,
                detail: reason.into(),
            });
            step.events.push(Event::Exited { code: None });
        } else {
            self.status(false, "Initializing Claude stream-json", &mut step);
        }
        Ok(step)
    }
    fn remember_stop(&mut self, marker: &str, by: &crate::chat::StopCause) {
        self.keep_stop_cause(marker, by);
    }

    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        if self.history_only {
            self.command(Command::Interrupt)
        } else {
            self.interrupt(StopBy::Reader)
        }
    }

    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        if self.history_only {
            return Err(READ_ONLY.into());
        }
        // Claude Code's stop reaches whichever turn it runs when it reads it.
        // What the person queued starts once this turn ends, so a stop that
        // comes late or interrupts the turn should not displace their queue.
        if !self.queued.is_empty() || !self.held.is_empty() {
            return Err(crate::chat::protocol::PERSON_QUEUED.into());
        }
        if !self.turn_start.is_started() {
            return Err("Claude Code has no turn under way to stop".into());
        }
        self.interrupt(StopBy::Daemon)
    }

    fn interrupt_by_owner(
        &mut self,
        _run: Option<crate::model::RunId>,
        subagents: bool,
    ) -> Result<Step, String> {
        if self.history_only {
            self.command(Command::Interrupt)
        } else {
            self.interrupt(StopBy::Owner { subagents })
        }
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        if self.history_only {
            match command {
                Command::LoadEarlier => {}
                Command::Refresh => return Ok(Step::default()),
                _ => {
                    return Err(READ_ONLY.into());
                }
            }
        }
        match command {
            Command::Prompt {
                text,
                attachments,
                mode,
            } => {
                // A command may replace the conversation, so what a Stop or
                // blocking failure left held waits for a message.
                let resumes = !text.trim_start().starts_with('/');
                Ok(
                    if mode == PromptMode::Queue
                        && self.async_input
                        && !self.activity.is_busy()
                        && !self.restart_takes_queue()
                        && self.queued.is_empty()
                    {
                        if resumes && !self.held.is_empty() {
                            // Validate and append behind older held messages first
                            // so a failed validation mutates nothing, then start
                            // the oldest message immediately unless held for sign-in.
                            let mut buffered =
                                self.send_prompt(text, attachments, PromptMode::Queue)?;
                            if self.held_state != BufferedState::ForSignIn {
                                self.release_reader_held(&mut buffered);
                                match self.send_held_now() {
                                    Ok(started) => {
                                        buffered.writes.extend(started.writes);
                                        buffered.events.extend(started.events);
                                        buffered.prompt_queued = false;
                                    }
                                    Err(message) => {
                                        self.held_state = BufferedState::ForReader;
                                        buffered.events.push(Event::Error {
                                            message,
                                            fatal: false,
                                        });
                                        self.publish_held(&mut buffered);
                                    }
                                }
                            }
                            buffered
                        } else {
                            let mut sent = self.send_prompt(text, attachments, PromptMode::Send)?;
                            if resumes {
                                self.turn_is_user_prompt = true;
                                self.release_reader_held(&mut sent);
                            }
                            sent
                        }
                    } else {
                        let was_busy = self.activity.is_busy();
                        let mut step = self.send_prompt(text, attachments, mode)?;
                        if resumes && !was_busy && mode == PromptMode::Send {
                            self.turn_is_user_prompt = true;
                        }
                        if resumes && self.restart_takes_queue() {
                            self.leave_held_to_restart(&mut step);
                        } else if resumes {
                            self.release_reader_held(&mut step);
                        }
                        if mode == PromptMode::Queue {
                            if resumes
                                && self.interruption.is_some()
                                && let Some(held) = self.held.last()
                            {
                                self.written_since_stop.push(held.input.preview.id.clone());
                            }
                            self.queue_for_restart(&mut step)?;
                        }
                        step
                    },
                )
            }
            Command::RemoveQueued { id } => {
                if let Some(at) = self
                    .held
                    .iter()
                    .position(|held| held.input.preview.id == id)
                {
                    self.held.remove(at);
                    if self.held.is_empty() {
                        self.held_state = BufferedState::NextTurn;
                    }
                    if let Some(at) = self
                        .written_since_stop
                        .iter()
                        .position(|since| *since == id)
                    {
                        self.written_since_stop.remove(at);
                        if self.written_since_stop.is_empty() {
                            // Nothing is left that says the rest may go.
                            self.leave_held_to_reader();
                        }
                    }
                    let deferred_generation = self.attention_generation.wrapping_sub(1);
                    if let Some(ended) = self.deferred_attention.get_mut(&deferred_generation)
                        && let Some(at) = ended
                            .written_since_stop
                            .iter()
                            .position(|since| *since == id)
                    {
                        ended.written_since_stop.remove(at);
                        if ended.written_since_stop.is_empty() {
                            self.leave_held_to_reader();
                        }
                    }
                    let mut step = Step::default();
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id,
                        removed: true,
                    }));
                    self.publish_held(&mut step);
                    return Ok(step);
                }
                if !self.queued.iter().any(|message| message.id == id) {
                    return Err("This Claude message is no longer queued".into());
                }
                // A Stop is taking it out of the queue already: it leaves
                // rather than being held.
                let held = self.holds_for_reader();
                if self.take_back_from_stop(&id) {
                    let mut step = Step::default();
                    self.publish_hold_change(held, &mut step);
                    return Ok(step);
                }
                self.control(json!({"subtype":"cancel_async_message", "message_uuid":id}))
            }
            Command::SendQueuedNow if !self.held.is_empty() => self.send_held_now(),
            Command::SendQueuedNow => self.request_send_now(),
            Command::SideQuestion(question) => self.side_question(question),
            Command::RunScheduled { prompt, wakeup } => self.run_scheduled(prompt, wakeup),
            // The daemon carries out a Stop, and the runtime shows the
            // schedule.
            Command::StopScheduled(_) | Command::RunMissed(_) | Command::ShowSchedule(_) => {
                Err("cagents keeps this conversation's schedule".into())
            }
            Command::StartQueued { .. }
            | Command::SetInterruptMode { .. }
            | Command::ListBranches
            | Command::Branch { .. } => Err("This operation is not supported by Claude".into()),
            Command::Answer {
                request_id,
                action,
                answers,
            } => self.answer(request_id, action, answers),
            Command::RevisePlan {
                request_id,
                text,
                attachments,
            } => self.revise_plan(request_id, text, attachments),
            Command::StopSubagent { id } => {
                // Claude Code stops an agent by its task, which is the agent
                // ID. A task frame names the call that started it; an agent
                // restored from history is known only by its launch.
                let task = self
                    .agent_task(&id)
                    .map(str::to_owned)
                    .ok_or("Claude has not reported a task for this subagent yet")?;
                self.control(json!({"subtype":"stop_task", "task_id":task}))
            }
            Command::Interrupt => self.interrupt(StopBy::Daemon),
            Command::SetModel { model, reasoning } => {
                if !self.ready {
                    return Err("Claude is still initializing".into());
                }
                let advertised = self
                    .models
                    .iter()
                    .find(|m| m.id == model)
                    .ok_or("Model is not advertised by this Claude session")?;
                if reasoning
                    .as_ref()
                    .is_some_and(|effort| !advertised.reasoning.contains(effort))
                {
                    return Err("Reasoning effort is not advertised for this Claude model".into());
                }
                self.control(
                    json!({"subtype":"set_model", "model":model, "_cagents_reasoning":reasoning}),
                )
            }
            Command::SetFastMode { enabled } => {
                if !self.ready || !self.capabilities().fast_mode {
                    return Err("Fast mode is unavailable for this Claude session".into());
                }
                if self
                    .controls
                    .values()
                    .any(|request| request["settings"].get("fastMode").is_some())
                {
                    return Err("Claude fast mode change is already pending".into());
                }
                self.control(
                    json!({"subtype":"apply_flag_settings", "settings":{"fastMode":enabled}}),
                )
            }
            Command::SetPermissionMode { mode } => {
                if !MODES.contains(&mode.as_str()) {
                    return Err("Unsupported Claude permission mode".into());
                }
                if mode == BYPASS {
                    // Marked as the person's own choice, the one thing that
                    // may restart the process.
                    let mut step = self.control(json!({
                        "subtype":"set_permission_mode", "mode":mode, (restart::CHOSEN):true,
                    }))?;
                    self.mode_chosen(&mode, &mut step);
                    return Ok(step);
                }
                let mut step =
                    self.control(json!({"subtype":"set_permission_mode", "mode":mode}))?;
                self.mode_chosen(&mode, &mut step);
                Ok(step)
            }
            Command::DismissPermissionDenial { tool_use_id } => {
                if tool_use_id.is_empty() || tool_use_id.len() > 4096 {
                    return Err("Invalid Claude denied tool identifier".into());
                }
                if !self.dismissed_denials.contains(&tool_use_id) {
                    self.dismissed_denials.push_back(tool_use_id.clone());
                    if self.dismissed_denials.len() > chat::PermissionDenial::LIMIT {
                        self.dismissed_denials.pop_front();
                    }
                }
                Ok(Step {
                    events: vec![Event::PermissionDenialDismissed { tool_use_id }],
                    ..Step::default()
                })
            }
            Command::RefreshPermissions => {
                // A read or change already asked for reports the settings as
                // they are once it is answered, so asking again adds nothing.
                let mut step = Step::default();
                if self.restoring_settings() {
                    self.permissions_wanted = true;
                } else if !self.asking_permissions(&mut step) {
                    let read = self.ask_permissions(json!({"subtype":"get_settings"}))?;
                    step.writes.extend(read.writes);
                }
                Ok(step)
            }
            Command::UpdatePermissionSettings { update } => {
                // One that starts and has yet to answer for the mode the person
                // chose may still be given its earlier one.
                if self.restoring_settings() || (!self.ready && self.chosen_mode_asked()) {
                    return Err("Claude is still starting, so the permission settings weren't changed. Make the change again once it's ready.".into());
                }
                if let chat::PermissionSettingsUpdate::RemoveRule { behavior, rule } = &update
                    && self.limits_with(*behavior, rule)
                {
                    return Err(
                        "This rule is the project’s. It stays while the project is off.".into(),
                    );
                }
                let mut step = Step::default();
                let asking = self.asking_permissions(&mut step);
                let mut pending = self
                    .controls
                    .iter_mut()
                    .filter(|(_, request)| permission_control(request));
                match pending.next() {
                    // A plain read is answered with the settings the change
                    // is then made to, so it waits for that answer.
                    Some((_, read))
                        if asking
                            && string(read, "subtype") == "get_settings"
                            && read.get("_cagents_permission_update").is_none()
                            && read.get("_cagents_deferred_update").is_none() =>
                    {
                        read["_cagents_deferred_update"] = json!(update);
                        // The change gets its own time, not what is left of
                        // the read's.
                        self.permissions_asked = Some(Instant::now());
                        Ok(step)
                    }
                    Some(_) if asking => Err(
                        "Wait for Claude to confirm the previous permission settings change".into(),
                    ),
                    _ => {
                        let request = match &self.permissions {
                            Some(settings) => {
                                json!({"subtype":"apply_flag_settings", "settings":settings.update(&update)?, "_cagents_permissions":true, "_cagents_permission_update":update})
                            }
                            // A chat that just came back has no settings yet,
                            // nor has one whose last change is unconfirmed.
                            // The change is made to what this read reports.
                            None => {
                                json!({"subtype":"get_settings", "_cagents_deferred_update":update})
                            }
                        };
                        let asked = self.ask_permissions(request)?;
                        step.writes.extend(asked.writes);
                        Ok(step)
                    }
                }
            }
            Command::Compact => {
                if !self.capabilities().compact {
                    return Err("This Claude session does not advertise /compact".into());
                }
                self.send_prompt("/compact".into(), vec![], PromptMode::Send)
            }
            Command::Slash { command } => {
                let name = command
                    .trim()
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if !self.commands.iter().any(|c| c.name == name) {
                    return Err("Slash command is not advertised by this Claude session".into());
                }
                self.send_prompt(
                    format!("/{}", command.trim().trim_start_matches('/')),
                    vec![],
                    PromptMode::Send,
                )
            }
            Command::ReadTextCopy { .. } => {
                Err("Text copies are served by the transcript cache".into())
            }
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } => {
                Err("File changes are served by the transcript cache".into())
            }
            Command::LoadLater => Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => {
                Err("History positions are served by the transcript cache".into())
            }
            Command::ResumeAfterLogin { failure, .. } => self.verify_login(failure),
            Command::Refresh => self.control(json!({"subtype":"get_context_usage"})),
            Command::LoadEarlier => Ok(self.load_earlier(true)?.unwrap_or_default()),
        }
    }
    fn fill_earlier(&mut self) -> Result<Option<Step>, String> {
        self.load_earlier(false)
    }

    fn branch_before(&mut self, item: &str, name: &str) -> Result<Step, String> {
        self.branch_message(item, name)
    }

    fn take_branch(&mut self) -> Option<branch::Branch> {
        self.branch.take()
    }
    fn expendable_write(&self, frame: &Value) -> bool {
        frame["type"] == "control_request"
            && frame["request_id"]
                .as_str()
                .and_then(|id| self.controls.get(id))
                .is_some_and(|request| request["_cagents_automatic"] == true)
    }
    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        let prompt = step
            .writes
            .iter()
            .find(|frame| frame["type"] == "user")
            .and_then(|frame| frame["uuid"].as_str())
            .ok_or("Claude did not prepare a compaction command")?;
        self.compaction.request(ManualCompaction {
            prompt: prompt.into(),
            boundary: false,
        });
        Ok(step)
    }

    fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
        let raw = self.pending.get(request_id)?;
        let offered = if string(&raw["request"], "subtype") == "elicitation" {
            matches!(action, "accept" | "decline" | "cancel")
        } else if plan::is_plan(raw) {
            // The mode a plan is approved into is limited where the agent's
            // own mode is known.
            action == chat::DENY || plan::offers(raw, action)
        } else {
            matches!(action, "allow" | "allow_session") || action == chat::DENY
        };
        offered.then_some(action == "allow_session")
    }
    fn compaction_pending(&self) -> bool {
        self.compaction.pending()
    }

    fn unread_prompts(&self) -> chat::UnreadPrompts {
        // Its queue lists those too.
        chat::UnreadPrompts::Known(Vec::new())
    }

    /// Claude Code reports a compaction, its own or `/compact`'s, by its
    /// `compacting` status until it clears it, writes the boundary, says it
    /// failed or ends the turn.
    fn compacting(&self) -> bool {
        self.activity.is_compacting()
    }

    /// Claude Code takes a "next" message into the running turn at its next
    /// step, or starts the next turn with it if none is left, once the
    /// person's turn has started. It says so as it queues the message, which
    /// stays out of the person's queue. A turn being stopped, making way for
    /// a Send now or compacting takes none.
    fn courier_steers(&self) -> bool {
        self.ready
            && self.async_input
            && self.activity.is_busy()
            && self.turn_start.is_confirmed()
            && self.interruption.is_none()
            && self.send_now.is_none()
            && self.send_now_request.is_none()
            && self.hand_over.is_none()
            && !self.compaction.pending()
            && self.courier.can_steer(Some(&self.attention_generation))
    }

    fn takes_courier_steers(&self) -> bool {
        self.async_input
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
        if !self.courier_steers() {
            return Err("Claude is not taking messages into this turn".into());
        }
        self.submit_prompt(text, attachments, PromptMode::Steer, true, None)
    }

    /// Until Claude Code starts the message or drops it: only then has it
    /// run or not. Claude Code holds what it took for the turn's next step,
    /// or the next turn, which can be minutes away.
    fn courier_steer_pending(&self) -> bool {
        self.courier.is_in_flight()
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), crate::chat::runtime::Rejection>> {
        self.courier.take_outcome()
    }

    fn courier_steer_unrun_at_close(&self) -> bool {
        self.courier.unrun_at_close()
    }

    fn unkept_change_at_exit(&self) -> Option<Item> {
        let unkept = !self.unconfirmed_permissions.is_empty()
            || self.controls.values().any(changes_permissions);
        unkept.then(|| {
            notice_item(
                format!("permission-settings:{}", uuid::Uuid::new_v4()),
                "The permission settings change wasn't kept",
                "Claude closed before it confirmed the change. Make it again if you still want it."
                    .into(),
            )
        })
    }

    fn busy_only_for_courier(&self) -> bool {
        // A turn Claude Code started since, of its own or for something
        // ahead of the message, is one to stop.
        self.awaiting_courier && self.pending.is_empty() && !self.turn_start.is_started()
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let held = self.holds_for_reader();
        let at_work = self.restart_holders() > 0;
        let mut step = self.receive_frame(frame)?;
        self.publish_hold_change(held, &mut step);
        step.events.retain_mut(|event| {
            // Settling a refused launch again, as a stop does, lists no
            // agent for it.
            if let Event::Subagent { id, .. } = &*event
                && self.refused_agents.contains(id)
                && !self.agent_started(id)
            {
                return false;
            }
            if let Event::Subagent {
                id,
                status,
                waiting,
                detail,
                background,
                ..
            } = event
                && self.is_superseded(id)
            {
                if !self.represented_agent(id) {
                    return false;
                }
                *status = Some(ToolStatus::Ended);
                *waiting = Some(false);
                *background = Some(false);
                *detail = Some("Superseded by a later run of this agent".into());
            }
            true
        });
        for event in &step.events {
            if let Event::Subagent {
                id,
                status: Some(status),
                ..
            } = event
            {
                self.recent_failed_agents.retain(|known| known != id);
                if *status == ToolStatus::Failed {
                    self.recent_failed_agents.push_back(id.clone());
                    if self.recent_failed_agents.len() > MAX_TOOLS {
                        self.recent_failed_agents.pop_front();
                    }
                }
            }
        }
        self.reconcile_waiting_agents(&mut step);
        self.review_stranded_agents(Instant::now());
        let live = self.background_tasks();
        if live != self.published_background_tasks {
            self.published_background_tasks = live;
            step.events.push(Event::BackgroundTasks(live));
        }
        if self.restart_holders() > 0 {
            self.background_reported = None;
        } else if at_work {
            self.background_reported = Some(Instant::now() + BACKGROUND_REPORT_GRACE);
            // What was queued behind work that kept the process goes to the
            // next one after all.
            self.queue_for_restart(&mut step)?;
        }
        self.settle_restart_wait(&mut step);
        self.publish_level_tasks(&mut step);
        // A conversation whose schedule cagents keeps shows that one.
        if let Some(schedule) = self.schedule.take_change()
            && !self.owned_schedule
        {
            step.events.push(Event::Schedule(schedule));
        }
        Ok(step)
    }
}
